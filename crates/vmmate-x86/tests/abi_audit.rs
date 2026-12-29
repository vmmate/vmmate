//! ABI audit: guest sequences that hand-written assembly, old runtimes, packers and
//! guest JIT compilers use and compiler-generated code does not, each run in the interpreter
//! (the oracle) and in the JIT with the shipped levers (Config::default: every 10.47/10.48
//! lever off; smc and the guest-fault handlers on, as in the product).
//!
//! A test that runs by default passes on main and so disproves its suspicion. One marked
//! `#[ignore = "audit: <item> ..."]` fails on main for the reason its comment gives; the item
//! names are those of the x86 ABI audit. To run one:
//!
//! ```text
//! export CARGO_TARGET_DIR=target/pregate-x86 \
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-Ctarget-cpu=apple-m1 -Ctarget-feature=-sb,-ssbs,-frintts'
//! cargo test -p vmmate-x86 --target aarch64-unknown-linux-gnu --test abi_audit --no-run
//! cd crates/vmmate-x86 && qemu-aarch64 -cpu neoverse-v1,sve=off -L /usr/aarch64-linux-gnu \
//!   ../../target/pregate-x86/aarch64-unknown-linux-gnu/debug/deps/abi_audit-<hash> --ignored --exact <test name>
//! ```
//!
//! On macOS every test here is ignored (they were checked under qemu-aarch64 on Linux only:
//! the i386 window, 4 KiB host pages for the smc layouts); the 64-bit ones run there by hand
//! with `cargo test -p vmmate-x86 --test abi_audit -- --ignored --exact <test name>`.
//! Its own test binary: smc and the guest-fault handlers are process-wide.

use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::native::{Intrinsic, NativeBind, NativeRet, WINDOW_PRE};
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode, decode, interp};

/// CF PF AF ZF SF OF.
const ARITH: u64 = 0x8d5;
/// The arithmetic flags and DF.
const FLAGS: u64 = ARITH | 0x400;

/// The handlers the product runs with (guest page faults, smc write protection of translated
/// pages) and the testkit lock.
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

fn window_of(bits32: bool) -> Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

/// A start state: RAX 100, RCX 7, RDX 0; RBX, RSI, RDI, RBP and RSP into the data region
/// (0x1000, 0x2000, 0x3000, 0x4000, 0x8000); R8-R15 distinct (64-bit only); no arithmetic
/// flag set; MXCSR 0x1f80; 0x10000 bytes of patterned data.
#[derive(Clone)]
struct Start {
    gpr: [u64; 16],
    rflags: u64,
    mxcsr: u32,
    data: Vec<u8>,
    bits32: bool,
    /// The FS and GS bases (0: flat).
    seg: [u64; 2],
}

fn start(bits32: bool) -> Start {
    let w = window_of(bits32);
    let mut gpr = [0u64; 16];
    gpr[0] = 100;
    gpr[1] = 7;
    gpr[3] = w.data + 0x1000;
    gpr[4] = w.data + 0x8000;
    gpr[5] = w.data + 0x4000;
    gpr[6] = w.data + 0x2000;
    gpr[7] = w.data + 0x3000;
    if !bits32 {
        for (k, r) in gpr.iter_mut().enumerate().skip(8) {
            *r = 0x0101_0101_0101_0101 * k as u64;
        }
    }
    Start {
        gpr,
        rflags: 0x202,
        mxcsr: 0x1f80,
        data: (0..0x10000u32).map(|k| (k * 7 + 3) as u8).collect(),
        bits32,
        seg: [0; 2],
    }
}

struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
}

/// Run `code` from `st` in a fresh emulator; `prep` runs after code and data are in place,
/// and a fault for which `on_fault` returns true is resumed from the state it left (as a guest
/// handler that fixes the cause and continues would).
fn exec_with(
    code: &[u8],
    st: &Start,
    mode: Mode,
    mut cfg: Config,
    prep: impl FnOnce(&mut Emulator),
    mut on_fault: impl FnMut(&mut CpuState, Fault) -> bool,
) -> End {
    let w = window_of(st.bits32);
    assert!(code.len() <= testkit::CODE_LIMIT && st.data.len() <= testkit::DATA_MAX);
    // SAFETY: the window is mapped read/write for the life of the process and setup()'s
    // lock makes this test its only user (a write-protected code page of an earlier run is
    // given back by the smc fault handler).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(st.data.as_ptr(), w.data as *mut u8, st.data.len());
    }
    cfg.bits32 = st.bits32;
    let mut emu = Emulator::with_config(mode, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    prep(&mut emu);
    let mut cpu = Box::new(CpuState::new());
    cpu.gpr = st.gpr;
    cpu.set_rflags(st.rflags);
    cpu.mxcsr = st.mxcsr;
    cpu.bits32 = st.bits32 as u64;
    [cpu.fs_base, cpu.gs_base] = st.seg;
    cpu.rip = w.code;
    let exit = loop {
        // SAFETY: the snippet's code, data and stack live in the window.
        match unsafe { emu.run(&mut cpu) } {
            Exit::Fault(f) if on_fault(&mut cpu, f) => {}
            e => break e,
        }
    };
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "stopped at an unexpected boundary: {exit:x?}"
    );
    // SAFETY: the data region, read after the run.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, st.data.len()) }.to_vec();
    End {
        cpu: *cpu,
        data,
        exit,
    }
}

fn exec(code: &[u8], st: &Start, mode: Mode, cfg: Config) -> End {
    exec_with(code, st, mode, cfg, |_| {}, |_, _| false)
}

/// The differences between the oracle's end state `a` and the JIT's `b` (empty: none): how
/// the run ended, registers, flags under `flags`, MXCSR's controls, XMM and YMM-high registers,
/// the x87 state and the data.
fn diff(a: &End, b: &End, flags: u64) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!(
            "  exit: oracle {:x?} JIT {:x?}
",
            a.exit, b.exit
        );
    }
    if matches!(a.exit, Exit::Fault(_)) && a.cpu.rip != b.cpu.rip {
        s += &format!(
            "  rip at the fault: oracle {:#x} JIT {:#x}
",
            a.cpu.rip, b.cpu.rip
        );
    }
    // (an i386 guest cannot reach R8-R15: generated code uses them as scratch)
    for r in 0..if a.cpu.bits32 != 0 { 8 } else { 16 } {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: oracle {:#x} JIT {:#x}
",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
    }
    let (fa, fb) = (a.cpu.rflags() & flags, b.cpu.rflags() & flags);
    if fa != fb {
        s += &format!(
            "  rflags: oracle {fa:#x} JIT {fb:#x} (mask {flags:#x})
"
        );
    }
    if (a.cpu.mxcsr ^ b.cpu.mxcsr) & 0xffc0 != 0 {
        s += &format!(
            "  mxcsr: oracle {:#x} JIT {:#x}
",
            a.cpu.mxcsr, b.cpu.mxcsr
        );
    }
    for r in 0..16 {
        if a.cpu.xmm[r] != b.cpu.xmm[r] {
            s += &format!(
                "  xmm{r}: oracle {:x?} JIT {:x?}
",
                a.cpu.xmm[r], b.cpu.xmm[r]
            );
        }
        if a.cpu.ymmh[r] != b.cpu.ymmh[r] {
            s += &format!(
                "  ymm{r} high: oracle {:x?} JIT {:x?}
",
                a.cpu.ymmh[r], b.cpu.ymmh[r]
            );
        }
    }
    let (xa, xb) = (format!("{:x?}", a.cpu.x87), format!("{:x?}", b.cpu.x87));
    if xa != xb || a.cpu.x87_cw_sw != b.cpu.x87_cw_sw {
        s += &format!(
            "  x87: oracle {xa} cw_sw {:#x}
       JIT    {xb} cw_sw {:#x}
",
            a.cpu.x87_cw_sw, b.cpu.x87_cw_sw
        );
    }
    if let Some(k) = (0..a.data.len()).find(|&k| a.data[k] != b.data[k]) {
        s += &format!(
            "  data[{k:#x}]: oracle {:#04x} JIT {:#04x}
",
            a.data[k], b.data[k]
        );
    }
    s
}

/// `body` in the interpreter and in the JIT (shipped levers) from [`start`] changed by `tweak`:
/// the differences, each line prefixed with the body.
fn differs(body: &str, bits32: bool, tweak: impl Fn(&mut Start)) -> String {
    let code = asm(body, bits32);
    let mut st = start(bits32);
    tweak(&mut st);
    let i = exec(&code, &st, Mode::Interp, Config::default());
    let j = exec(&code, &st, Mode::Jit, Config::default());
    let d = diff(&i, &j, FLAGS);
    if d.is_empty() {
        d
    } else {
        format!(
            "{body}
{d}"
        )
    }
}

/// Every body of `bodies` gives the same end state in both executors.
fn all_same(bodies: &[&str], bits32: bool) {
    let _g = setup();
    let bad: Vec<String> = bodies
        .iter()
        .map(|b| differs(b, bits32, |_| {}))
        .filter(|d| !d.is_empty())
        .collect();
    assert!(
        bad.is_empty(),
        "interpreter vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}

// ---------------------------------------------------------------------------------------------
// 1. Flags
// ---------------------------------------------------------------------------------------------

/// Item F1:
/// flag_rw's liveness takes every flag as dead at an x64 CALL, indirect CALL and RET, at the
/// block's end (translate.rs live_out) and in the look-ahead (Jit::live_in_uncached), which a
/// Jcc, JMP or fall-through before the CALL or RET reaches.
#[test]
#[ignore = "audit: F1 x64 flags dead at CALL/RET, every site"]
fn x64_flags_cross_calls_and_returns() {
    let _g = setup();
    let bodies = [
        // a caller's flags into its callee, the CALL ending the block (mORMot 2's
        // reference-count helper shape: github.com/synopse/mORMot2, Arnaud Bouchez; MPL/GPL/LGPL)
        "cmp %rbx,%rax; call 2f; jmp 3f; 2: setb %dl; ret; 3: nop",
        // ... the CALL reached through the look-ahead (JRCXZ ends the block before it)
        "cmp %rbx,%rax; jrcxz 1f; nop; 1: call 2f; jmp 3f; 2: setb %dl; ret; 3: nop",
        // ... through an indirect CALL
        "lea 2f(%rip),%r8; cmp %rbx,%rax; call *%r8; jmp 3f; 2: setb %dl; ret; 3: nop",
        // a callee's flags back to its caller, the RET ending the block
        "call 2f; setb %dl; jmp 3f; 2: cmp %rbx,%rax; ret; 3: nop",
        // ... the RET reached through the look-ahead
        "call 2f; setb %dl; jmp 3f; 2: cmp %rbx,%rax; jrcxz 4f; nop; 4: ret; 3: nop",
        // PUSH target; RET as a jump (protector dispatch), flags live across it
        "lea 2f(%rip),%r8; cmp %rbx,%rax; push %r8; ret; ud2; 2: setb %dl",
    ];
    let bad: Vec<String> = bodies
        .iter()
        .map(|b| differs(b, false, |_| {}))
        .filter(|d| !d.is_empty())
        .collect();
    assert!(
        bad.is_empty(),
        "interpreter vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}

/// Item F2: flag_rw said BT/BTS/BTR/BTC write SF, OF, AF and PF. Hardware (Intel and AMD;
/// checked on an EPYC 9004) and the interpreter keep them, and the JIT's own bit_test kept
/// them only while ZF was live as well (translate.rs bit_test: keep_zf), so with ZF dead
/// after the BT the producer before it was dropped and SF/OF/PF read the BT's own shift
/// record.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn flags_survive_bt() {
    all_same(
        &[
            "cmp %ebx,%eax; bt $0,%ecx; sets %dl; xor %esi,%esi",
            "cmp %rbx,%rax; bt %rcx,%rdx; setl %dl; xor %esi,%esi",
            "mov $0x7f,%r8b; add $1,%r8b; bts $3,%ecx; seto %dl; xor %esi,%esi",
            "cmp %rbx,%rax; btr %rcx,(%rbx); setp %dl; setc %dh; xor %esi,%esi",
            "sub %ebx,%eax; btc $7,(%rsi); setle %dl; xor %esi,%esi",
            "cmp %ebx,%eax; bt %ecx,%edx; lahf; xor %esi,%esi",
            "stc; inc %eax; bt $1,%ecx; seto %dl; adc $0,%esi",
            // a loop: the flags cross BT and the back edge
            "mov $5,%ecx; 1: cmp $3,%ecx; bt $0,%ecx; jl 2f; inc %edx; 2: dec %ecx; jnz 1b",
        ],
        false,
    );
}

/// Disproved: BT with ZF live (the documented rule: ZF unchanged) keeps every flag, and counts
/// that are zero or mask to zero keep the flags in both executors (SHL/SHR/SAR/ROL/ROR/RCL/RCR
/// by CL and by an immediate, SHLD/SHRD), as do REP CMPS/SCAS with RCX = 0.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn zero_counts_and_bt_with_zf_keep_flags() {
    all_same(
        &[
            "cmp %ebx,%eax; bt $0,%ecx; sets %dl; setz %dh",
            "cmp %rbx,%rax; mov $0,%cl; shl %cl,%rdx; setb %r8b; setl %r9b",
            "cmp %rbx,%rax; mov $32,%cl; shl %cl,%edx; setb %r8b; setl %r9b; xor %esi,%esi",
            "cmp %rbx,%rax; mov $64,%cl; sar %cl,%rdx; setb %r8b; setl %r9b; xor %esi,%esi",
            "cmp %rbx,%rax; mov $32,%cl; rol %cl,%edx; setb %r8b; seto %r9b; xor %esi,%esi",
            "cmp %rbx,%rax; mov $32,%cl; rcr %cl,%edx; setb %r8b; seto %r9b; xor %esi,%esi",
            "cmp %rbx,%rax; mov $32,%cl; shld %cl,%eax,%edx; setb %r8b; setl %r9b; xor %esi,%esi",
            "cmp %rbx,%rax; shl $0,%edx; ror $0,%rdx; setb %r8b; setl %r9b; xor %esi,%esi",
            "cmp %rbx,%rax; mov $0,%ecx; repe cmpsb; setb %r8b; setl %r9b; xor %esi,%esi",
            "cmp %rbx,%rax; mov $0,%ecx; repne scasw; setb %r8b; setl %r9b; xor %esi,%esi",
            "cmp %rbx,%rax; mov $0,%ecx; rep movsb; rep stosq; setb %r8b; setl %r9b; xor %esi,%esi",
        ],
        false,
    );
}

/// Disproved: CF lives through INC/DEC, LEA, LOOP and JRCXZ from one loop round to the next
/// (multi-precision add and subtract loops of hand-written bignum code: the back edge is a
/// block link), and through a DEC/JNZ loop into a SETC after it.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn carry_chains_cross_loop_back_edges() {
    let _g = setup();
    let bodies = [
        // rsi + rdi -> rbx, 6 limbs, DEC/JNZ
        "mov $6,%ecx; clc; 1: mov (%rsi),%rax; adc (%rdi),%rax; mov %rax,(%rbx); lea 8(%rsi),%rsi;          lea 8(%rdi),%rdi; lea 8(%rbx),%rbx; dec %ecx; jnz 1b; setc %dl",
        // the same with LOOP, and SBB into memory
        "mov $6,%ecx; stc; 1: mov (%rsi),%rax; sbb %rax,(%rdi); lea 8(%rsi),%rsi; lea 8(%rdi),%rdi;          loop 1b; setc %dl; sbb %r8,%r8",
        // INC as the pointer step, JRCXZ as the exit
        "mov $5,%ecx; stc; 1: jrcxz 2f; mov (%rsi),%eax; adc %eax,(%rdi); inc %rsi; inc %rdi;          dec %rcx; jmp 1b; 2: adc $0,%edx",
        // CF set before a counted loop and read after it
        "mov $1000,%ecx; stc; 1: dec %ecx; jnz 1b; setc %dl; adc %rax,%rax",
        // ADCX/ADOX chains keep CF and OF apart
        "xor %edx,%edx; mov $4,%ecx; 1: adcx (%rsi),%r8; adox (%rdi),%r9; lea 8(%rsi),%rsi;          lea 8(%rdi),%rdi; dec %ecx; jnz 1b; setc %dl; seto %dh",
    ];
    let bad: Vec<String> = bodies
        .iter()
        .map(|b| {
            differs(b, false, |st| {
                // limbs that carry: all ones
                st.data[0x2000..0x2040].fill(0xff);
                st.data[0x3000..0x3040].fill(0xff);
            })
        })
        .filter(|d| !d.is_empty())
        .collect();
    assert!(
        bad.is_empty(),
        "interpreter vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}

/// Disproved: the direction flag is read at every string instruction (not assumed clear at
/// calls or block entries): backward copies, a callee entered with DF set, STD/CLD in a loop.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn direction_flag_is_never_assumed_clear() {
    all_same(
        &[
            "std; mov $5,%ecx; rep movsb; lodsb; stosw; scasb; cmpsb; cld; mov $3,%ecx; rep movsb",
            "std; call 2f; cld; jmp 3f; 2: mov $4,%ecx; rep stosb; lodsl; ret; 3: nop",
            "mov $20,%edx; 1: std; lodsb; cld; stosb; add $2,%rsi; dec %edx; jnz 1b",
            "std; lea 2f(%rip),%r8; jmp *%r8; 2: mov $9,%ecx; rep movsw; pushfq; pop %rax; cld",
        ],
        false,
    );
}

/// Disproved: flags live into an indirect JMP's target (jump tables whose cases read the
/// compare before the dispatch), through `call next; pop`, across SAHF/LAHF and PUSHF/POPF round
/// trips, and into CMOV/SETcc/Jcc after a partial writer (INC, DEC keep CF; BT keeps ZF).
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn flags_into_indirect_jumps_and_partial_writers() {
    all_same(
        &[
            "cmp %rbx,%rax; lea 2f(%rip),%r8; jmp *%r8; ud2; 2: setb %dl; setl %dh",
            "cmp %rbx,%rax; lea 2f(%rip),%r8; mov %r8,(%rbx); jmp *(%rbx); ud2; 2: jb 3f; mov $5,%dl; 3: nop",
            "cmp %rbx,%rax; call 1f; 1: pop %r8; setb %dl; setne %dh",
            "cmp %rbx,%rax; lahf; mov %ah,%dl; xor %eax,%eax; mov %dl,%ah; sahf; setb %r8b; sets %r9b; seto %r10b",
            "cmp %rbx,%rax; pushfq; xor %edx,%edx; popfq; setb %r8b; setl %r9b; pushfq; pop %r10",
            "stc; inc %edx; dec %rsi; jc 2f; mov $9,%r8d; 2: sbb %r9,%r9",
            "test %edx,%edx; bt $2,%ecx; ja 2f; mov $9,%r8d; 2: setbe %r9b; cmovbe %rbx,%r10",
            "cmp %rbx,%rax; jrcxz 2f; loop 3f; 3: jb 4f; mov $1,%dl; 4: nop; 2: nop",
        ],
        false,
    );
}

/// The sweep behind the "disproved" flag items: every instruction below after each producer
/// (a POPF of all six flags, a CMP, STC; INC) and before each consumer (PUSHF, SETL, SETBE,
/// SETP, SETO), 12,135 bodies: shifts, rotates and double shifts by CL and by immediates of
/// 0 to 64 on every operand size, the bit, multiply, exchange, string, BMI and SSE-compare
/// families. The executors may differ only after DIV/IDIV, BSF/BSR and TZCNT/LZCNT, where the
/// interpreter keeps the flags the manuals call undefined and the JIT, trusting flag_rw's
/// "written", drops their producer; CPUs do not agree there either (an EPYC 9004 clears SF
/// and PF after DIV and rewrites all six after BSF and TZCNT), so no software can rely on it.
/// About 12 minutes under qemu; `SWEEP_SHARD=k/n` runs one of n parts.
#[test]
#[ignore = "audit sweep: 12,135 flag bodies, about 12 minutes under qemu"]
fn flag_sweep() {
    let _g = setup();
    let producers = [
        "mov $0xad7,%r14d; push %r14; popfq",
        "cmp %r12,%r13",
        "stc; inc %r13d",
    ];
    let mut xs: Vec<String> = [
        "bt $3,%rax",
        "bt %rcx,%rax",
        "bts $7,%eax",
        "btr %ecx,%edx",
        "btc $1,%dx",
        "btw $3,(%rbx)",
        "mov $70,%edx; btl %edx,(%rbx)",
        "mov $-9,%rdx; btq %rdx,(%rbx)",
        "mov $-9,%edx; btsl %edx,(%rbx)",
        "btsq $9,(%rbx)",
        "btcw $35,(%rbx)",
        "bsf %rdx,%rax",
        "bsr %rdx,%rax",
        "bsf %edx,%eax",
        "bsr %dx,%ax",
        "mov $0,%edx; bsf %rdx,%rax",
        "mov $0,%edx; bsr %edx,%eax",
        "mov $0,%edx; bsf %edx,%eax",
        "mov $0,%edx; bsf %dx,%ax",
        "mul %rcx",
        "mulb %cl",
        "mulw %cx",
        "mull %ecx",
        "imul %rcx,%rax",
        "imul $3,%ecx,%eax",
        "imulw %cx",
        "imulb %cl",
        "imul $-5,%rcx,%rax",
        "imul %cx,%ax",
        "mov $0,%edx; or $1,%cl; div %rcx",
        "mov $0,%edx; or $1,%cl; divl %ecx",
        "mov $0,%edx; mov $7,%cl; mov $0x123,%eax; div %cl",
        "mov $0,%edx; or $1,%cl; idiv %rcx",
        "tzcnt %rdx,%rax",
        "lzcnt %edx,%eax",
        "popcnt %rdx,%rax",
        "mov $0,%edx; tzcnt %edx,%eax",
        "mov $0,%edx; lzcnt %rdx,%rax",
        "mov $0,%edx; popcnt %edx,%eax",
        "andn %rcx,%rdx,%rax",
        "bextr %rcx,%rdx,%rax",
        "blsr %rdx,%rax",
        "blsi %edx,%eax",
        "blsmsk %rdx,%rax",
        "bzhi %rcx,%rdx,%rax",
        "cmpxchg %rcx,%rdx",
        "cmpxchg %cl,%dl",
        "mov %edx,%eax; cmpxchg %ecx,%edx",
        "cmpxchg %cx,(%rbx)",
        "lock cmpxchg %rcx,(%rbx)",
        "mov (%rbx),%eax; lock cmpxchg %ecx,(%rbx)",
        "xadd %rcx,%rdx",
        "xadd %cl,(%rbx)",
        "neg %rdx",
        "negb %dl",
        "inc %dl",
        "decw %dx",
        "adc %rcx,%rdx",
        "sbb %cl,%dl",
        "adc $0,%edx",
        "sbbw $-1,%dx",
        "sahf",
        "lahf",
        "cmc",
        "not %rdx",
        "xchg %rdx,%rcx",
        "lea 1(%rdx),%rdx",
        "movzbl %dl,%edx",
        "bswap %edx",
        "cdqe",
        "cqo",
        "mov $0,%ecx; repe cmpsb",
        "mov $0,%ecx; repne scasb",
        "mov $0,%ecx; rep movsb",
        "mov $3,%ecx; rep movsb",
        "mov $3,%ecx; repe cmpsb",
        "mov $3,%ecx; repne scasw",
        "cmpsb",
        "scasl",
        "mov $1,%ecx; repe cmpsq",
        "comiss %xmm1,%xmm0",
        "ucomisd %xmm1,%xmm0",
        "ptest %xmm1,%xmm0",
        "adcx %rcx,%rdx",
        "adox %rcx,%rdx",
        "mulx %rcx,%rdx,%rax",
        "shlx %rcx,%rdx,%rax",
        "rorx $5,%rdx,%rax",
        "xlat",
        "cpuid",
        "pause",
        "movslq %edx,%rax",
        "cmovl %rcx,%rdx",
        "setg %dl",
        "cmpxchg16b (%rbx)",
        "cmpxchg8b (%rbx)",
    ]
    .iter()
    .map(|x| x.to_string())
    .collect();
    for op in ["shl", "shr", "sar", "rol", "ror", "rcl", "rcr"] {
        for (sfx, reg) in [("b", "%dl"), ("w", "%dx"), ("l", "%edx"), ("q", "%rdx")] {
            for cnt in [0u32, 1, 7, 8, 9, 16, 17, 31, 32, 33, 64] {
                xs.push(format!("mov ${cnt},%cl; {op}{sfx} %cl,{reg}"));
                if cnt != 1 {
                    xs.push(format!("{op}{sfx} ${cnt},{reg}"));
                } else {
                    xs.push(format!("{op}{sfx} {reg}"));
                }
            }
        }
    }
    for op in ["shld", "shrd"] {
        for (sfx, r1, r2, r9) in [
            ("w", "%cx", "%dx", "%r9w"),
            ("l", "%ecx", "%edx", "%r9d"),
            ("q", "%rcx", "%rdx", "%r9"),
        ] {
            for cnt in [0u32, 1, 5, 16, 17, 31, 32, 33] {
                xs.push(format!(
                    "mov %rcx,%r9; mov ${cnt},%cl; {op}{sfx} %cl,{r9},{r2}"
                ));
                xs.push(format!("{op}{sfx} ${cnt},{r1},{r2}"));
            }
        }
    }
    let consumers = [
        "pushfq; pop %r15",
        "setl %r15b",
        "setbe %r15b",
        "setp %r15b",
        "seto %r15b",
    ];
    // (a body's prelude, the part before its last instruction, runs before the producer)
    let mut bodies = Vec::new();
    for x in &xs {
        let (pre, inst) = match x.rfind("; ") {
            Some(p) => (&x[..p], &x[p + 2..]),
            None => ("nop", x.as_str()),
        };
        for p in &producers {
            for c in &consumers {
                bodies.push((x.as_str(), format!("{pre}; {p}; {inst}; {c}")));
            }
        }
    }
    let (shard, shards): (usize, usize) = std::env::var("SWEEP_SHARD")
        .ok()
        .and_then(|v| {
            let (a, b) = v.split_once('/')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((0, 1));
    let mut st = start(false);
    (st.gpr[2], st.gpr[12], st.gpr[13]) = (
        0x8000_0000_8421_0f35,
        0x7fff_ffff_0000_00ff,
        0x0000_0001_8000_0080,
    );
    let mut bad = Vec::new();
    for (ci, chunk) in bodies.chunks(100).enumerate() {
        if ci % shards != shard {
            continue;
        }
        // one assembler run per chunk
        let mut src = String::new();
        for (k, (_, b)) in chunk.iter().enumerate() {
            src += &format!("_c{k}:\n{}\n", b.replace("; ", "\n"));
        }
        src += "_end:\n";
        let obj = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}"));
        for (k, (x, body)) in chunk.iter().enumerate() {
            let code = obj.func(&format!("c{k}")).to_vec();
            let i = exec(&code, &st, Mode::Interp, Config::default());
            let j = exec(&code, &st, Mode::Jit, Config::default());
            let d = diff(&i, &j, FLAGS);
            let known = ["div", "bsf", "bsr", "tzcnt", "lzcnt"]
                .iter()
                .any(|n| x.contains(n));
            if !d.is_empty() && !known {
                bad.push(format!("{body}\n{d}"));
            }
        }
    }
    assert!(bad.is_empty(), "interpreter vs JIT:\n{}", bad.join("\n"));
}

/// The bodies of [`flags_at_a_fault_are_the_guests`]: (start RFLAGS, body, a string form whose
/// RDI runs into a protected page, the arithmetic flags an AMD EPYC reports in the signal
/// context at the fault). RAX 100, RBX 0x1234, RCX 7, RDX 0; RDI is 0x10 (never mapped), or
/// three bytes before the protected page with RSI at three equal bytes.
const AT_FAULT: &[(u64, &str, bool, u64)] = &[
    // (a) a producer whose flags the code after the fault overwrites: a divide error, a
    // store, a load, a load behind a Jcc (the flags cross a block edge), ADD, a partial
    // writer (DEC keeps SUB's CF)
    (
        0x202,
        "cmp %rbx,%rax; mov $0,%ecx; div %ecx; nop",
        false,
        0x85,
    ),
    (
        0x202,
        "cmp %rbx,%rax; movl $1,(%rdi); xor %edx,%edx",
        false,
        0x85,
    ),
    (
        0x202,
        "cmp %rbx,%rax; mov (%rdi),%edx; test %edx,%edx",
        false,
        0x85,
    ),
    (
        0x202,
        "cmp %ebx,%eax; jne 1f; nop; 1: mov (%rdi),%edx; test %edx,%edx",
        false,
        0x85,
    ),
    (
        0x202,
        "add %ebx,%eax; mov (%rdi),%edx; test %edx,%edx",
        false,
        0,
    ),
    (
        0x202,
        "cmp %ebx,%eax; mov $0,%ecx; div %ecx; nop",
        false,
        0x85,
    ),
    (
        0x202,
        "sub $1,%ecx; dec %eax; mov (%rdi),%edx; test %edx,%edx",
        false,
        0x4,
    ),
    // (b) REP SCAS and REP CMPS faulting in their fourth iteration: the third comparison's
    // flags (100 - 0xfc; equal bytes), not the CMP's before the instruction
    (
        0x202,
        "cmp %ebx,%eax; mov $8,%ecx; repne scasb; nop",
        true,
        0x11,
    ),
    (
        0x202,
        "cmp %ebx,%eax; mov $8,%ecx; repe cmpsb; nop",
        true,
        0x44,
    ),
    // (c) BT and BTS on memory with only ZF read after them, the incoming flags in RFLAGS
    (
        0xad6,
        "btl $0,(%rdi); setz %dl; xor %esi,%esi",
        false,
        0x8d4,
    ),
    (
        0xad6,
        "btsl $0,(%rdi); setz %dl; xor %esi,%esi",
        false,
        0x8d4,
    ),
];

/// [`AT_FAULT`] under `cfg` in 64-bit or 32-bit code: what differs from the oracle (every
/// instruction through the interpreter helper, which takes faults as the JIT does; the plain
/// interpreter cannot take a host fault) or from the CPU's flags, one line per body.
fn at_fault_differences(cfg: Config, bits32: bool) -> Vec<String> {
    let helper = Config {
        interp_only: true,
        ..Config::default()
    };
    let w = window_of(bits32);
    // (a host page: 16 KiB on Apple Silicon macOS)
    // SAFETY: plain libc query.
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let hole = w.data + 0x4000;
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    let mut bad = Vec::new();
    for &(rflags, body, string, cpu) in AT_FAULT {
        if bits32 && body.contains("%rax") {
            continue;
        }
        let text = if bits32 {
            body.replace("%rdi", "%edi")
        } else {
            body.to_string()
        };
        let code = asm(&text, bits32);
        let mut st = start(bits32);
        st.rflags = rflags;
        (st.gpr[0], st.gpr[1], st.gpr[2], st.gpr[3]) = (100, 7, 0, 0x1234);
        (st.gpr[6], st.gpr[7]) = if string {
            (w.data + 0x7fd, hole - 3)
        } else {
            (0x10, 0x10)
        };
        let run = |c: Config| {
            let e = exec_with(
                &code,
                &st,
                Mode::Jit,
                c,
                |_| {
                    if string {
                        protect(hole, ps, libc::PROT_NONE);
                    }
                },
                |_, _| {
                    protect(hole, ps, rw);
                    false
                },
            );
            protect(hole, ps, rw);
            e
        };
        let i = run(helper);
        let j = run(cfg);
        assert!(matches!(i.exit, Exit::Fault(_)), "{body}: {:?}", i.exit);
        let d = diff(&i, &j, FLAGS);
        if !d.is_empty() {
            bad.push(format!("{body}: the helper against the JIT\n{d}"));
        }
        for (who, e) in [("helper", &i), ("JIT", &j)] {
            let got = e.cpu.flags.rflags() & ARITH;
            if got != cpu {
                bad.push(format!("{body}: {who} flags {got:#x}, a CPU {cpu:#x}"));
            }
        }
    }
    bad
}

/// Item F3: the exception context's EFLAGS. Flag liveness ignores faults, so a producer
/// whose flags the code after the faulting instruction overwrites emits nothing and the
/// fault reports an earlier producer's flags; REP CMPS and REP SCAS write theirs after the
/// loop; BT on memory with only ZF read cuts RFLAGS down before its operand is read. A
/// handler that reads or keeps ContextRecord->EFlags (exception-driven control flow in
/// protectors, a debugger) sees flags no CPU would report. Exact under Config::fault_flags,
/// in 64-bit and 32-bit code (i386 where the window below 4 GiB can be mapped, on macOS in
/// the signed runner), against the interpreter and against a CPU's flags; alone and with the
/// engine's levers (every, ic: Jcc chains on NZCV, CF into INC/DEC and call continuations
/// elide records only where no fault reads them).
#[test]
fn flags_at_a_fault_are_the_guests() {
    let _g = setup();
    let on = Config {
        fault_flags: true,
        ..Config::default()
    };
    let levers = on.with_levers("every,ic").expect("levers");
    let widths = testkit::guest_widths();
    let mut bad = Vec::new();
    for cfg in [on, levers] {
        for &bits32 in widths {
            bad.extend(at_fault_differences(cfg, bits32));
        }
    }
    assert!(bad.is_empty(), "at the fault:\n{}", bad.join("\n"));
}

// ---------------------------------------------------------------------------------------------
// 2. Registers and state across calls
// ---------------------------------------------------------------------------------------------

/// Disproved: the x87 control word (rounding, precision) and MXCSR (rounding, FTZ/DAZ) a
/// caller sets are in force in its callees and after they return, the x87 stack depth and
/// YMM upper halves survive calls and legacy SSE code, and a 32-bit write clears the upper
/// half where an 8/16-bit one keeps it.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn fp_modes_and_register_halves_cross_calls() {
    all_same(
        &[
            // RC = toward zero in the x87 control word: FISTP in a callee
            "movw $0xe7f,(%rbx); fldcw (%rbx); fld1; fadd %st(0),%st; fld1; fdivrp %st,%st(1); call 2f;              fnstcw 16(%rbx); jmp 3f; 2: fld %st(0); fistpl 8(%rbx); fstpl 24(%rbx); ret; 3: nop",
            // MXCSR RC = up and FTZ: a callee's conversions and a divide
            "movl $0xdf80,(%rbx); ldmxcsr (%rbx); call 2f; stmxcsr 4(%rbx); jmp 3f;              2: mov $1,%eax; cvtsi2ss %eax,%xmm0; mov $3,%eax; cvtsi2ss %eax,%xmm1; divss %xmm1,%xmm0;              cvtss2si %xmm0,%edx; movss %xmm0,8(%rbx); ret; 3: nop",
            // three values on the x87 stack across a call that uses two more
            "fld1; fldpi; fldl2e; call 2f; faddp; fmulp; fstpl (%rbx); fnstsw %ax; jmp 3f;              2: fldz; fld1; faddp; fstpl 8(%rbx); ret; 3: nop",
            // YMM upper halves across a call that runs legacy SSE on the same registers
            "vmovdqu (%rsi),%ymm0; vmovdqu 32(%rsi),%ymm5; call 2f; vmovdqu %ymm0,(%rbx); vmovdqu %ymm5,32(%rbx);              jmp 3f; 2: movaps (%rdi),%xmm0; paddd %xmm0,%xmm5; ret; 3: nop",
            // upper halves of 32/16/8-bit writes
            "mov $-1,%rax; mov $-1,%rdx; mov $-1,%r8; mov %ebx,%eax; mov %bx,%dx; mov %bl,%r8b;              mov $-1,%r9; xor %r9d,%r9d; mov $-1,%r10; movzwl %bx,%r10d; mov $-1,%r11; cmovb %ebx,%r11d",
        ],
        false,
    );
}

/// Disproved: bytes below RSP (the red zone leaf functions and hand-written code use) survive
/// instructions that run through the interpreter helper and a guest call beside them.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn bytes_below_rsp_survive_helpers() {
    all_same(
        &[
            "mov %rax,-8(%rsp); mov %rcx,-128(%rsp); cpuid; pushfq; popfq; mov $3,%cl; rcl %cl,%rdx;              fnstenv -96(%rsp); mov -8(%rsp),%r8; mov -128(%rsp),%r9; mov -104(%rsp),%r10",
            "movq $0x1234,-16(%rsp); lea -64(%rsp),%rsp; call 2f; lea 64(%rsp),%rsp; mov -16(%rsp),%r8;              jmp 3f; 2: ret; 3: nop",
        ],
        false,
    );
}

// ---------------------------------------------------------------------------------------------
// 3. Return addresses and the call stack
// ---------------------------------------------------------------------------------------------

/// Disproved: the return ring only predicts. A callee that pops its return address, replaces
/// it, returns with RET imm16, a PUSH/RET used as a jump, calls that never return (4,200 of
/// them: more than the ring holds) and a stack switched between CALL and RET all end where
/// the interpreter ends.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn unpaired_calls_and_returns() {
    all_same(
        &[
            "call 2f; mov $1,%dl; jmp 3f; 2: pop %r8; add $2,%r8; jmp *%r8; 3: nop",
            "call 2f; mov $1,%dl; nop; nop; nop; mov $2,%dh; jmp 3f; 2: addq $2,(%rsp); ret; 3: nop",
            "push %rax; push %rcx; call 2f; jmp 3f; 2: mov 8(%rsp),%r8; ret $16; 3: nop",
            "lea 2f(%rip),%r8; push %r8; ret; ud2; 2: mov $7,%dl",
            "mov $4200,%ecx; 1: call 2f; 2: add $8,%rsp; dec %ecx; jnz 1b; call 4f; jmp 3f; 4: ret; 3: nop",
            "mov $50,%ecx; 1: call 2f; dec %ecx; jnz 1b; jmp 3f; 2: test $1,%cl; jz 4f; ret; 4: pop %r8; jmp *%r8; 3: nop",
            // a second stack: the callee returns on another stack to another caller's address
            "lea 0x800(%rbx),%r8; lea 5f(%rip),%r9; mov %r9,(%r8); call 2f; mov $1,%dl; jmp 3f;              2: mov %rsp,%r10; mov %r8,%rsp; ret; 5: mov %r10,%rsp; add $8,%rsp; mov $2,%dl; 3: nop",
            // recursion deeper than the ring, unwound by RET
            "mov $5000,%ecx; call 2f; jmp 3f; 2: dec %ecx; jz 4f; call 2b; 4: inc %rdx; ret; 3: test %edx,%edx",
        ],
        false,
    );
    all_same(
        &[
            "call 2f; mov $1,%dl; jmp 3f; 2: pop %esi; add $2,%esi; jmp *%esi; 3: nop",
            "call 1f; 1: pop %esi; sub $5,%esi; cmp %ebx,%eax; call 2f; jb 3f; mov $1,%dl; jmp 3f; 2: ret $0; 3: nop",
        ],
        true,
    );
}

/// Disproved: code entered in the middle of an instruction the translator already decoded
/// (overlapping instructions of obfuscators) is translated from the entered address.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn jump_into_the_middle_of_an_instruction() {
    all_same(
        &[
            // b8 <b2 05 eb 00>: MOV EAX, imm32 whose immediate is MOV DL,5; JMP +0
            "mov $2,%ecx; 1: .byte 0xb8, 0xb2, 0x05, 0xeb, 0x00; dec %ecx; jnz 1b+1; inc %edx",
            // eb ff c0: JMP into its own last byte, then INC EAX (ff c0)
            ".byte 0xeb, 0xff, 0xc0; inc %edx",
        ],
        false,
    );
}

// ---------------------------------------------------------------------------------------------
// 4. Memory ordering and atomicity
// ---------------------------------------------------------------------------------------------

/// Disproved (one thread): locked and implicitly locked read-modify-writes give the
/// interpreter's results and flags for operands that are aligned, cross a 16-byte boundary,
/// and cross a page.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn locked_operations_on_split_operands() {
    let _g = setup();
    let mut bad = Vec::new();
    for off in [0x0u32, 0x3f, 0x7, 0xffd, 0xffe, 0xff9] {
        let body = format!(
            "lea {off}(%rbx),%r8; lock addl $0x7fffffff,(%r8); lock incq (%r8); lock xadd %rcx,(%r8);              xchg %rdx,(%r8); mov (%r8),%rax; lock cmpxchg %rcx,(%r8); lock cmpxchg %rsi,(%r8);              lock btsw $9,(%r8); lock negl (%r8); lock orb $0x80,(%r8); lock subw %cx,(%r8);              lock decl (%r8); pushfq; pop %r9; xor %edx,%edx; mov (%r8),%eax; lock cmpxchg8b (%r8);              movnti %rdi,8(%r8); sfence"
        );
        let d = differs(&body, false, |_| {});
        if !d.is_empty() {
            bad.push(d);
        }
    }
    assert!(
        bad.is_empty(),
        "interpreter vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}

/// Item M1: ADC and SBB with a memory destination write their flags before the store
/// (translate.rs Op::Adc | Op::Sbb: set_flags, then write_rmw). When the store faults and
/// the instruction runs again (here: the store hits the write-protected page of its own
/// block, so smc drops the block and the run loop executes the instruction alone, fault.rs
/// smc_fault's SMC_STEP), the second run takes the first run's carry out as its carry in.
/// The interpreter gives 5 + 0 + CF = 6; the JIT stores 5. Globals beside code on one host
/// page (16 KiB on Apple silicon: the tail of .text and the head of .data,
/// a packer's RWX section) take this path for the page's first 64 writes.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn adc_to_a_page_of_its_own_code() {
    all_same(
        &[
            "stc; adcq $0,1f(%rip); mov 1f(%rip),%rax; jmp 2f; 1: .quad 5; 2: nop",
            "stc; sbbl $0,1f(%rip); mov 1f(%rip),%eax; jmp 2f; 1: .long 5; 2: nop",
            // the 64-bit increment of a 32-bit compiler: ADD lo; ADC hi
            "addl $1,1f(%rip); adcl $0,1f+4(%rip); mov 1f(%rip),%rax; jmp 2f; 1: .quad 0xffffffff; 2: nop",
        ],
        false,
    );
}

/// Disproved: every other read-modify-write, exchange, string store, PUSH/POP and x87 store
/// whose destination is on its own block's write-protected page restarts cleanly.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn other_stores_to_a_page_of_their_own_code() {
    let _g = setup();
    let mut bad = Vec::new();
    for inst in [
        "addq $3,1f(%rip)",
        "xadd %rcx,1f(%rip)",
        "xchg %rcx,1f(%rip)",
        "incl 1f(%rip)",
        "decw 1f(%rip)",
        "negq 1f(%rip)",
        "notb 1f(%rip)",
        "shll %cl,1f(%rip)",
        "sarq $3,1f(%rip)",
        "rclq $1,1f(%rip)",
        "rorl %cl,1f(%rip)",
        "shld %cl,%eax,1f(%rip)",
        "btsl $3,1f(%rip)",
        "btcq %rcx,1f(%rip)",
        "cmpxchg %rcx,1f(%rip)",
        "lock addl $1,1f(%rip)",
        "lock xadd %ecx,1f(%rip)",
        "lock cmpxchg %ecx,1f(%rip)",
        "popq 1f(%rip)",
        "lea 1f(%rip),%rdi; movsb",
        "lea 1f(%rip),%rdi; stosq",
        "lea 1f(%rip),%rdi; mov $3,%ecx; rep movsw",
        "lea 1f+8(%rip),%rsp; push %rcx; lea 0x100(%rbx),%rsp",
        "fld1; fldpi; fstpl 1f(%rip); fnstsw %ax",
        "fld1; fldpi; fistpl 1f(%rip); fnstsw %ax",
        "movdqu %xmm3,1f(%rip)",
        "setb 1f(%rip)",
        "cmp %rbx,%rax; cmovb %rax,%rcx; mov %rcx,1f(%rip)",
    ] {
        let body = format!(
            "stc; {inst}; pushfq; pop %r9; mov 1f(%rip),%r8; jmp 2f; .p2align 4; 1: .quad 0x8000000000000005, 7; 2: nop"
        );
        let d = differs(&body, false, |_| {});
        if !d.is_empty() {
            bad.push(d);
        }
    }
    assert!(
        bad.is_empty(),
        "interpreter vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}

fn protect(addr: u64, len: usize, prot: i32) {
    // SAFETY: whole host pages of the testkit window (ours under the lock).
    let r = unsafe { libc::mprotect(addr as *mut libc::c_void, len, prot) };
    assert_eq!(r, 0, "mprotect");
}

/// `body` with the data page at 0xc000 (where RBX and RDI point) protected with `prot`; the
/// guest "handler" gives the page back and continues at the faulting instruction. The oracle
/// is the interpreter helper under the same handler.
fn resumed(body: &str, prot: i32) -> String {
    resumed_to(body, prot, None)
}

/// [`resumed`]; with `want`, the quadword at 0xc000 (5 at the start) must also end as that
/// value in both executors (forms the JIT hands to the interpreter helper have no second
/// opinion otherwise).
fn resumed_to(body: &str, prot: i32, want: Option<u64>) -> String {
    let code = asm(body, false);
    let mut st = start(false);
    let page = testkit::window().data + 0xc000;
    st.gpr[3] = page;
    st.gpr[7] = page;
    st.data[0xc000..0xc008].copy_from_slice(&5u64.to_le_bytes());
    let run = |cfg: Config| {
        let mut faults = 0;
        // what the handler is shown: the flags, the registers and the data
        let mut seen = (0, [0u64; 16], Vec::new());
        let e = exec_with(
            &code,
            &st,
            Mode::Jit,
            cfg,
            |_| protect(page, 0x4000, prot),
            |c, f| {
                faults += 1;
                protect(page, 0x4000, libc::PROT_READ | libc::PROT_WRITE);
                if faults == 1 {
                    // SAFETY: the window's data region, readable again.
                    let data = unsafe {
                        std::slice::from_raw_parts(
                            testkit::window().data as *const u8,
                            st.data.len(),
                        )
                    };
                    seen = (c.rflags() & FLAGS, c.gpr, data.to_vec());
                }
                f == Fault::PageFault && faults == 1
            },
        );
        protect(page, 0x4000, libc::PROT_READ | libc::PROT_WRITE);
        (e, faults, seen)
    };
    let (i, fi, si) = run(Config {
        interp_only: true,
        ..Config::default()
    });
    let (j, fj, sj) = run(Config::default());
    assert_eq!((fi, fj), (1, 1), "{body}: one fault in each executor");
    let mut d = diff(&i, &j, FLAGS);
    // x86 faults are precise: at the fault nothing of the instruction is visible yet (a
    // string instruction: nothing of the faulting element)
    if si.0 != sj.0 {
        d += &format!(
            "  rflags at the fault: oracle {:#x} JIT {:#x}
",
            si.0, sj.0
        );
    }
    for r in 0..16 {
        if si.1[r] != sj.1[r] {
            d += &format!(
                "  r{r} at the fault: oracle {:#x} JIT {:#x}
",
                si.1[r], sj.1[r]
            );
        }
    }
    if let Some(k) = (0..si.2.len()).find(|&k| si.2[k] != sj.2[k]) {
        d += &format!(
            "  data[{k:#x}] at the fault: oracle {:#04x} JIT {:#04x}
",
            si.2[k], sj.2[k]
        );
    }
    if let Some(w) = want {
        for (who, e) in [("oracle", &i), ("JIT", &j)] {
            let v = u64::from_le_bytes(e.data[0xc000..0xc008].try_into().unwrap());
            if v != w {
                d += &format!(
                    "  the quadword at 0xc000: {who} {v:#x}, x86 {w:#x}
"
                );
            }
        }
    }
    if d.is_empty() {
        d
    } else {
        format!(
            "{body}
{d}"
        )
    }
}

/// Item M1 again, through a guest handler: the store of `stc; adc $0,(%rbx)` faults on a
/// read-only page, the handler makes the page writable and continues (a write barrier, a
/// copy-on-access scheme, a lazily committed table). x86 reports CF = 1 at the fault and
/// stores 6; the JIT reported the ADC's own carry out (0) and stored 5. RCL and RCR, the
/// other instructions whose input is a flag they write, did the same in the interpreter
/// (which is also the JIT's helper for their 8, 16 and 64-bit forms).
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn adc_restarted_by_a_guest_handler() {
    let _g = setup();
    let bad: Vec<String> = [
        "stc; adcq $0,(%rbx)",
        "stc; sbbq $0,(%rbx)",
        "stc; adcb $0xff,(%rbx)",
        "stc; adcw %cx,(%rbx)",
        "stc; sbbl %ecx,0x20(%rbx,%rdx,4)",
        "mov $0x2468,%edx; stc; adcq $0x1000,-0x12340(%rbx,%rdx,8)",
        "stc; lock adcl $0,(%rbx)",
    ]
    .iter()
    .map(|b| resumed(b, libc::PROT_READ))
    .chain(
        [
            ("stc; adcq $0,(%rbx)", 6),
            ("stc; sbbq $0,(%rbx)", 4),
            ("stc; rcll $1,(%rbx)", 0xb),
            ("stc; rclq $1,(%rbx)", 0xb),
            ("stc; rcrb $1,(%rbx)", 0x82),
            ("stc; rcrw %cl,(%rbx)", 0x1600),
        ]
        .iter()
        .map(|&(b, want)| resumed_to(b, libc::PROT_READ, Some(want))),
    )
    .filter(|d| !d.is_empty())
    .collect();
    assert!(
        bad.is_empty(),
        "interpreter helper vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}

/// Item M2: CMPS advanced RSI before it read [RDI] (translate.rs cmps_loop: ldr [rsi];
/// string_step(rsi); ldr [rdi]), so a fault on the second operand that a handler resolved
/// restarted the compare one element further along the first string.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn cmps_restarted_by_a_guest_handler() {
    let _g = setup();
    let bad: Vec<String> = [
        "cmpsb",
        "cmpsq",
        "cmpsw",
        "mov $4,%ecx; repe cmpsb",
        "mov $4,%ecx; repne cmpsl",
        "std; cmpsl; cld",
        "std; mov $2,%ecx; repe cmpsq; cld",
        // (SCAS has one memory operand: nothing moves before its read)
        "scasl",
        "mov $3,%ecx; repne scasw",
    ]
    .iter()
    .map(|b| resumed(b, libc::PROT_NONE))
    .filter(|d| !d.is_empty())
    .collect();
    assert!(
        bad.is_empty(),
        "interpreter helper vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}

/// Disproved: the other instructions restart cleanly after a fault a guest handler resolves
/// (stores to a read-only page; reads of an unreadable one).
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn other_instructions_restarted_by_a_guest_handler() {
    let _g = setup();
    let mut bad = Vec::new();
    for b in [
        "stc; xadd %rcx,(%rbx)",
        "xchg %rcx,(%rbx)",
        "stc; incl (%rbx)",
        "negq (%rbx)",
        "shll %cl,(%rbx)",
        "stc; rclq $1,(%rbx)",
        "btsl $3,(%rbx)",
        "cmpxchg %rcx,(%rbx)",
        // every other read-modify-write form, with a carry in and flags to lose: nothing of
        // the instruction shows at its store's fault (the checks of `resumed`)
        "stc; addq $3,(%rbx)",
        "stc; subw %cx,(%rbx)",
        "stc; andb $0x0f,(%rbx)",
        "stc; orl %ecx,0x20(%rbx,%rdx,4)",
        "mov $0x2468,%edx; stc; xorq $-1,-0x12340(%rbx,%rdx,8)",
        "stc; decw (%rbx)",
        "stc; incb (%rbx)",
        "stc; negb (%rbx)",
        "stc; notl (%rbx)",
        "stc; shlq $3,(%rbx)",
        "stc; sarw $1,(%rbx)",
        "stc; shrb %cl,(%rbx)",
        "mov $0x2468,%edx; stc; sarq %cl,-0x12340(%rbx,%rdx,8)",
        "stc; roll $3,(%rbx)",
        "stc; rorw %cl,(%rbx)",
        "stc; rcll $1,(%rbx)",
        "stc; rcrl %cl,(%rbx)",
        "stc; rcrb $1,(%rbx)",
        "stc; shld $4,%eax,(%rbx)",
        "stc; shrd %cl,%rax,(%rbx)",
        "mov $0x2468,%edx; stc; shld %cl,%eax,-0x12340(%rbx,%rdx,8)",
        "stc; btrq $2,(%rbx)",
        "stc; btcl %ecx,(%rbx)",
        "stc; btsw %cx,(%rbx)",
        "cmp %rbx,%rax; btsq $0,(%rbx); seto %dl",
        "xor %eax,%eax; btrl %ecx,(%rbx); setz %dl",
        "stc; lock subl $1,(%rbx)",
        "stc; lock xadd %ecx,(%rbx)",
        "stc; lock btsl $1,(%rbx)",
        "stc; setb (%rbx)",
        "stc; cmovb %rax,%rcx; mov %rcx,(%rbx)",
        "lock addl $1,(%rbx)",
        "push %rax; popq (%rbx)",
        "movsb",
        "mov $3,%ecx; rep movsq",
        "stosl",
        "fld1; fldpi; fstpl (%rbx); fnstsw %ax",
        "fld1; fistpl (%rbx); fnstsw %ax",
        "movups %xmm2,(%rbx)",
        "lea 8(%rbx),%rsp; push %rcx; mov %rbp,%rsp",
        "lea 8(%rbx),%rsp; call 2f; 2: mov %rbp,%rsp",
    ] {
        let d = resumed(b, libc::PROT_READ);
        if !d.is_empty() {
            bad.push(d);
        }
    }
    for b in [
        "lodsq; scasb; add (%rbx),%rax",
        "mov %rdi,%rsi; movsb",
        "mov %rdi,%rsi; lodsw",
        "mov %rbx,%rsp; pop %rcx; mov %rbp,%rsp",
        "adc (%rbx),%rax",
        "fldl (%rbx); fnstsw %ax",
        "xlat",
        "mov $2,%ecx; repne scasb",
        "cmp %rax,(%rbx); cmovb (%rbx),%rcx",
        "imul $3,(%rbx),%rcx",
        "pushq (%rbx); pop %rcx",
    ] {
        let d = resumed(b, libc::PROT_NONE);
        if !d.is_empty() {
            bad.push(d);
        }
    }
    assert!(
        bad.is_empty(),
        "interpreter helper vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}

// ---------------------------------------------------------------------------------------------
// 5. Self-modifying and generated code
// ---------------------------------------------------------------------------------------------

/// Item S1: a host page whose writes missed its code 64 times in a row is given up (smc.rs
/// MAX_FAULTS: left writable, never watched again), and Config::given_up_checks, which makes
/// its blocks compare their bytes at entry, is off in the shipped configuration. Code in that
/// page that is patched later runs stale: the loop below stores to a byte beside the code 200
/// times, then the code patches the immediate of an instruction it already ran.
const GIVEN_UP: &str = "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; 2: mov $0x11111111,%eax; test %edx,%edx; jnz 3f; inc %edx; movl $0x22222222,2b+1(%rip); jmp 2b; 7: .byte 0; 3: nop";

/// As GIVEN_UP, with the patched instruction reached through an indirect jump, so in a block
/// of its own (the translator follows GIVEN_UP's `jmp 2b`: there the patched instruction is
/// also part of the block that patches it).
const GIVEN_UP_FAR: &str = "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; 2: mov $0x11111111,%eax; test %edx,%edx; jnz 3f; inc %edx; movl $0x22222222,2b+1(%rip); lea 2b(%rip),%r8; jmp *%r8; 7: .byte 0; 3: nop";

/// As GIVEN_UP_FAR, through a direct branch that was taken, and so linked, before the store.
const GIVEN_UP_LINKED: &str = "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; 2: mov $0x11111111,%eax; cmp $2,%edx; je 3f; inc %edx; cmp $2,%edx; jne 4f; movl $0x22222222,2b+1(%rip); 4: test %edx,%edx; jnz 2b; 7: .byte 0; 3: nop";

/// As GIVEN_UP, with the store right before the instruction it patches (never run before).
const GIVEN_UP_AHEAD: &str = "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; movl $0x22222222,2f+1(%rip); 2: mov $0x11111111,%eax; jmp 3f; 7: .byte 0; 3: nop";

/// As GIVEN_UP_AHEAD with other kinds of store: string, stack, exchange, bit, SSE, x87, a
/// masked store through RDI.
const GIVEN_UP_STORES: &[&str] = &[
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; lea 2f+1(%rip),%rdi; mov $0x22222222,%eax; stosl; 2: mov $0x11111111,%eax; jmp 3f; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; lea 8f(%rip),%rsi; lea 2f+1(%rip),%rdi; mov $4,%ecx; rep movsb; 2: mov $0x11111111,%eax; jmp 3f; 8: .long 0x22222222; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; movabs $0x90909022222222b8,%r8; mov %rsp,%r9; lea 2f+8(%rip),%rsp; push %r8; mov %r9,%rsp; 2: mov $0x11111111,%eax; nop; nop; nop; jmp 3f; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; movabs $0x90909022222222b8,%r8; push %r8; popq 2f(%rip); 2: mov $0x11111111,%eax; nop; nop; nop; jmp 3f; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; mov $0x22222222,%r8d; xchg %r8d,2f+1(%rip); 2: mov $0x11111111,%eax; jmp 3f; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; mov $0x11111111,%r8d; xadd %r8d,2f+1(%rip); 2: mov $0x11111111,%eax; jmp 3f; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; btsl $0,2f+1(%rip); 2: mov $0x11111110,%eax; jmp 3f; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; mov $0x22222222,%r8d; movbe %r8d,2f+1(%rip); 2: mov $0x11111111,%eax; jmp 3f; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; mov $0x22222222,%r8d; movd %r8d,%xmm1; movd %xmm1,2f+1(%rip); 2: mov $0x11111111,%eax; jmp 3f; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; fildl 8f(%rip); fistpl 2f+1(%rip); 2: mov $0x11111111,%eax; jmp 3f; 8: .long 0x22222222; 7: .byte 0; 3: nop",
    "xor %edx,%edx; mov $200,%ecx; 1: movb $0,7f(%rip); dec %ecx; jnz 1b; mov $0x22222222,%r8d; movd %r8d,%xmm1; mov $-1,%r8d; movd %r8d,%xmm2; lea 2f+1(%rip),%rdi; maskmovdqu %xmm2,%xmm1; 2: mov $0x11111111,%eax; jmp 3f; 7: .byte 0; 3: nop",
];

#[test]
#[ignore = "audit: S1 code on a given-up page is never checked again"]
fn code_patched_after_its_page_was_given_up() {
    all_same(&[GIVEN_UP, GIVEN_UP_FAR, GIVEN_UP_AHEAD], false);
}

/// The bodies whose end state differs between the interpreter and the JIT with the entry check
/// (VMMATE_X86_GIVENUP_CHECK=1, Config::given_up_checks), each with its differences.
fn given_up_checked(bodies: &[&str]) -> Vec<String> {
    let _g = setup();
    let mut bad = Vec::new();
    for b in bodies {
        let code = asm(b, false);
        let st = start(false);
        let i = exec(&code, &st, Mode::Interp, Config::default());
        let j = exec(
            &code,
            &st,
            Mode::Jit,
            Config {
                given_up_checks: true,
                ..Config::default()
            },
        );
        let d = diff(&i, &j, FLAGS);
        if !d.is_empty() {
            bad.push(format!("{b}: {d}"));
        }
    }
    bad
}

/// Item S1 with the entry check: the blocks of the given-up page compare their bytes at entry,
/// so code patched from another block runs as written, also through a branch linked before
/// the store. What the check costs and what making it the default needs is in the report
/// ("S1").
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn code_patched_from_another_block_runs_with_the_entry_check() {
    let bad = given_up_checked(&[GIVEN_UP_FAR, GIVEN_UP_LINKED]);
    assert!(
        bad.is_empty(),
        "interpreter vs JIT with the entry check: {}",
        bad.join("; ")
    );
}

/// Item S1, a store that patches an instruction of the block it is in (straight ahead, or
/// behind a direct jump the translator follows): on a given-up page the store does not fault
/// and the entry check has already passed. With the check on, a block ends after every
/// instruction that can write memory (interp::may_store), so the patched instruction is in a
/// later block.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn code_patched_in_its_own_block_on_a_given_up_page() {
    let mut bodies = vec![GIVEN_UP, GIVEN_UP_AHEAD];
    bodies.extend_from_slice(GIVEN_UP_STORES);
    let bad = given_up_checked(&bodies);
    assert!(
        bad.is_empty(),
        "interpreter vs JIT with the entry check: {}",
        bad.join("; ")
    );
}

/// interp::may_store decides where those blocks end: every form here that writes memory must
/// be known as a store, and the common loads must not be (that would only cost). A form the
/// decoder refuses is #UD in both executors and ends its block anyway.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn every_store_form_is_known_as_one() {
    const STORES: &[&str] = &[
        "mov %eax,(%rbx)",
        "movb $1,(%rbx)",
        "add %eax,(%rbx)",
        "adc %eax,(%rbx)",
        "incl (%rbx)",
        "negl (%rbx)",
        "notl (%rbx)",
        "shll $1,(%rbx)",
        "shll %cl,(%rbx)",
        "shld $3,%eax,(%rbx)",
        "rcll $1,(%rbx)",
        "rorl %cl,(%rbx)",
        "btsl $1,(%rbx)",
        "btrl %eax,(%rbx)",
        "btcl $1,(%rbx)",
        "xchg %eax,(%rbx)",
        "xadd %eax,(%rbx)",
        "cmpxchg %ecx,(%rbx)",
        "cmpxchg8b (%rbx)",
        "cmpxchg16b (%rbx)",
        "lock orl $0,(%rbx)",
        "setne (%rbx)",
        "push %rax",
        "pushq (%rbx)",
        "pushq $1",
        "pushfq",
        "popq (%rbx)",
        "call *%rax",
        "call *(%rbx)",
        "enter $8,$0",
        "movsb",
        "movsq",
        "rep stosq",
        "stosl",
        "movnti %eax,(%rbx)",
        "movbe %eax,(%rbx)",
        "movups %xmm0,(%rbx)",
        "movaps %xmm0,(%rbx)",
        "movapd %xmm0,(%rbx)",
        "movdqu %xmm0,(%rbx)",
        "movdqa %xmm0,(%rbx)",
        "movntps %xmm0,(%rbx)",
        "movntdq %xmm0,(%rbx)",
        "movss %xmm0,(%rbx)",
        "movsd %xmm0,(%rbx)",
        "movd %xmm0,(%rbx)",
        "movq %xmm0,(%rbx)",
        "movlps %xmm0,(%rbx)",
        "movhps %xmm0,(%rbx)",
        "movlpd %xmm0,(%rbx)",
        "movhpd %xmm0,(%rbx)",
        "pextrb $1,%xmm0,(%rbx)",
        "pextrw $1,%xmm0,(%rbx)",
        "pextrd $1,%xmm0,(%rbx)",
        "pextrq $1,%xmm0,(%rbx)",
        "extractps $1,%xmm0,(%rbx)",
        "maskmovdqu %xmm1,%xmm0",
        "maskmovq %mm1,%mm0",
        "movq %mm0,(%rbx)",
        "movd %mm0,(%rbx)",
        "movntq %mm0,(%rbx)",
        "vmovups %ymm0,(%rbx)",
        "vmovdqa %ymm0,(%rbx)",
        "vmovntdq %ymm0,(%rbx)",
        "vmovss %xmm0,(%rbx)",
        "vmovq %xmm0,(%rbx)",
        "vmovd %xmm0,(%rbx)",
        "vmovlps %xmm0,(%rbx)",
        "vmovhpd %xmm0,(%rbx)",
        "vextractf128 $1,%ymm0,(%rbx)",
        "vextracti128 $1,%ymm0,(%rbx)",
        "vextractps $1,%xmm0,(%rbx)",
        "vpextrd $1,%xmm0,(%rbx)",
        "vpextrw $1,%xmm0,(%rbx)",
        "vmaskmovps %ymm0,%ymm1,(%rbx)",
        "vmaskmovpd %xmm0,%xmm1,(%rbx)",
        "vpmaskmovd %ymm0,%ymm1,(%rbx)",
        "vpmaskmovq %xmm0,%xmm1,(%rbx)",
        "vcvtps2ph $0,%xmm0,(%rbx)",
        "fstpl (%rbx)",
        "fstps (%rbx)",
        "fsts (%rbx)",
        "fstpt (%rbx)",
        "fistpl (%rbx)",
        "fistpll (%rbx)",
        "fists (%rbx)",
        "fisttpl (%rbx)",
        "fisttpll (%rbx)",
        "fbstp (%rbx)",
        "fnstcw (%rbx)",
        "fnstsw (%rbx)",
        "fnstenv (%rbx)",
        "fnsave (%rbx)",
        "stmxcsr (%rbx)",
        "fxsave (%rbx)",
        "xsave (%rbx)",
        "sgdt (%rbx)",
        "sidt (%rbx)",
        "smsw (%rbx)",
        "sldt (%rbx)",
        "str (%rbx)",
        "mov %fs,(%rbx)",
        "call .+5",
        "int $0x80",
        "syscall",
        "push %fs",
        "movabs %eax,0x1122334455667788",
        "xsaveopt (%rbx)",
        "xsavec (%rbx)",
    ];
    const LOADS: &[&str] = &[
        "mov (%rbx),%eax",
        "add (%rbx),%eax",
        "cmp %eax,(%rbx)",
        "cmpl $1,(%rbx)",
        "testl $1,(%rbx)",
        "movzbl (%rbx),%eax",
        "movslq (%rbx),%rax",
        "lea 8(%rbx),%rax",
        "imul (%rbx),%eax",
        "divl (%rbx)",
        "btl $1,(%rbx)",
        "cmovne (%rbx),%eax",
        "jmp *(%rbx)",
        "pop %rax",
        "ret",
        "leave",
        "lodsb",
        "cmpsb",
        "scasb",
        "nopw 0(%rax,%rax,1)",
        "movups (%rbx),%xmm0",
        "movaps (%rbx),%xmm0",
        "movss (%rbx),%xmm0",
        "movq (%rbx),%xmm0",
        "addps (%rbx),%xmm0",
        "ucomiss (%rbx),%xmm0",
        "pxor (%rbx),%xmm0",
        "vmovups (%rbx),%ymm0",
        "vaddps (%rbx),%ymm1,%ymm0",
        "fldl (%rbx)",
        "faddl (%rbx)",
        "fildl (%rbx)",
        "fldcw (%rbx)",
        "add %eax,%ebx",
        "mov %rax,%rbx",
        "movaps %xmm0,%xmm1",
    ];
    // 32-bit code: the forms 64-bit code does not have
    const STORES32: &[&str] = &[
        "pusha",
        "pushaw",
        "pushf",
        "push %es",
        "push %ds",
        "push %fs",
        "lcall $0x23,$0x1000",
        "lcall *(%ebx)",
        "call *%eax",
        "into",
        "enter $8,$1",
        "mov %eax,0x1000",
        ".byte 0x67; movsb",
        ".byte 0x67; movsl",
        ".byte 0x67; stosl",
        ".byte 0xf3, 0x67, 0xaa",
    ];
    const LOADS32: &[&str] = &[
        "bound %eax,(%ebx)",
        "popa",
        "mov 0x1000,%eax",
        ".byte 0x67; lodsb",
        ".byte 0x67; cmpsb",
        ".byte 0x67; scasl",
    ];
    let decoded =
        |src: &str, bits32: bool| decode::decode_mode(&asm(src, bits32), 0x1000, bits32).ok();
    let (mut bad, mut refused) = (Vec::new(), Vec::new());
    for (list, bits32, want) in [
        (STORES, false, true),
        (LOADS, false, false),
        (STORES32, true, true),
        (LOADS32, true, false),
    ] {
        for s in list {
            match decoded(s, bits32) {
                Some(i) if interp::may_store(&i) != want => bad.push(*s),
                Some(_) => {}
                None => refused.push(*s),
            }
        }
    }
    eprintln!("not decoded: {refused:?}");
    assert!(
        bad.is_empty(),
        "stores not known as stores, or loads taken as stores: {bad:?}"
    );
    assert!(refused.len() <= 12, "the decoder refused {refused:?}");
}

/// Two runs of one emulator: `body` runs from `st1`, then `patch` (offset, bytes) is written
/// over the code (with `Emulator::invalidate` of exactly those bytes when `tell`), and it runs
/// again from `st2`: the second run's end state.
fn rerun_patched(
    code: &[u8],
    st1: &Start,
    st2: &Start,
    patch: (usize, &[u8]),
    tell: bool,
    mode: Mode,
) -> End {
    let w = testkit::window();
    // SAFETY: as in exec_with.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut emu = Emulator::with_config(mode, Config::default());
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut last = None;
    for (round, st) in [st1, st2].into_iter().enumerate() {
        if round == 1 {
            // SAFETY: inside the code region (a write-protected page is given back by smc).
            unsafe {
                std::ptr::copy_nonoverlapping(
                    patch.1.as_ptr(),
                    (w.code + patch.0 as u64) as *mut u8,
                    patch.1.len(),
                );
            }
            if tell {
                emu.invalidate(w.code + patch.0 as u64, patch.1.len() as u64);
            }
        }
        // SAFETY: the data region.
        unsafe {
            std::ptr::copy_nonoverlapping(st.data.as_ptr(), w.data as *mut u8, st.data.len())
        };
        let mut cpu = Box::new(CpuState::new());
        cpu.gpr = st.gpr;
        cpu.set_rflags(st.rflags);
        cpu.mxcsr = st.mxcsr;
        cpu.rip = w.code;
        // SAFETY: code, data and stack live in the window.
        let exit = unsafe { emu.run(&mut cpu) };
        // SAFETY: the data region.
        let data =
            unsafe { std::slice::from_raw_parts(w.data as *const u8, st.data.len()) }.to_vec();
        last = Some(End {
            cpu: *cpu,
            data,
            exit,
        });
    }
    last.unwrap()
}

/// Item S2: a block's flag elision rests on bytes its liveness look-ahead read at its
/// successors (Jit::live_in: up to 48 instructions, through JMPs and both sides of a Jcc), but
/// the block is dropped only for writes to its own bytes (Block::covers). Here the block
/// `cmp; jrcxz` saw `xor %ecx,%ecx` (writes every flag) on another page; that instruction is then
/// replaced by `setb %cl` and the emulator is told (FlushInstructionCache gives exactly this
/// range). The interpreter sets CL from the CMP; the kept block computed no flags.
#[test]
#[ignore = "audit: S2 a block is kept when code its flag look-ahead read is rewritten"]
fn successor_rewritten_after_the_lookahead_read_it() {
    let _g = setup();
    let code = asm(
        "cmp %rbx,%rax; jrcxz 2f; xor %esi,%esi; jmp 9f; 2: jmp 8f; .org 0x8000; 8: xor %ecx,%ecx; nop; 9: nop",
        false,
    );
    let mut st1 = start(false);
    st1.gpr[1] = 1;
    let mut st2 = start(false);
    (st2.gpr[0], st2.gpr[1], st2.gpr[3]) = (1, 0, 2);
    let mut bad = Vec::new();
    for tell in [true, false] {
        let i = rerun_patched(
            &code,
            &st1,
            &st2,
            (0x8000, &[0x0f, 0x92, 0xc1]),
            tell,
            Mode::Interp,
        );
        let j = rerun_patched(
            &code,
            &st1,
            &st2,
            (0x8000, &[0x0f, 0x92, 0xc1]),
            tell,
            Mode::Jit,
        );
        let d = diff(&i, &j, FLAGS);
        if !d.is_empty() {
            bad.push(format!(
                "invalidate called: {tell}
{d}"
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "interpreter vs JIT, second run:
{}",
        bad.join(
            "
"
        )
    );
}

/// Disproved: an instruction another block already ran is patched (by a third block, with no
/// notification: smc's write protection sees it) and runs as written; so does a callee whose
/// first bytes its caller's block read, and a jump slot rewritten between two calls through it.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn code_and_slots_rewritten_between_runs() {
    all_same(
        &[
            "mov $2,%ecx; 1: call 2f; movb $9,2f+1(%rip); dec %ecx; jnz 1b; jmp 3f; .p2align 6; 2: mov $5,%dl; add %dl,%dh; ret; 3: nop",
            "lea 2f(%rip),%r8; mov %r8,(%rbx); call *(%rbx); lea 4f(%rip),%r8; mov %r8,(%rbx); call *(%rbx); jmp 3f;              2: mov $1,%dl; ret; 4: mov $2,%dh; ret; 3: nop",
            "mov $3,%ecx; 1: jmp 2f; 5: dec %ecx; jnz 1b; jmp 3f; 2: nop; nop; movw $0x05eb,2b(%rip); jmp 5b;              nop; inc %edx; jmp 5b; 3: nop",
        ],
        false,
    );
}

// ---------------------------------------------------------------------------------------------
// 6. Instruction semantics both executors share
// ---------------------------------------------------------------------------------------------

/// The exit of `body` (32-bit code) in each executor and its end state in the JIT.
fn runs32(body: &str) -> (Exit, End) {
    let code = asm(body, true);
    let st = start(true);
    let i = exec(&code, &st, Mode::Interp, Config::default());
    let j = exec(&code, &st, Mode::Jit, Config::default());
    (i.exit, j)
}

/// Item D1: 32-bit code with the address-size prefix on JCXZ/LOOP (they test CX, not ECX) and
/// on string instructions (SI/DI/CX) was refused by the decoder (decode.rs: `d.addr16 &&
/// !d.addr16_used`), so both executors raised #UD where every CPU runs it: hand-written and
/// 16-bit-ported assembly. (16-bit register addressing, [bx+si], is still refused.)
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn i386_address_size_prefix_forms() {
    let _g = setup();
    let mut bad = Vec::new();
    for (body, reg, want) in [
        // ECX = 0x10000: CX is zero, so JCXZ jumps
        (
            "mov $0x10000,%ecx; jcxz 2f; mov $1,%edx; 2: nop",
            2usize,
            0u64,
        ),
        ("mov $0x20001,%ecx; jcxz 2f; mov $1,%edx; 2: nop", 2, 1),
        // LOOPW counts CX: 0x10002 -> 2 rounds, and leaves ECX's upper half
        ("mov $0x10002,%ecx; 1: inc %edx; .byte 0x67; loop 1b", 2, 2),
        (
            "mov $0x10002,%ecx; 1: inc %edx; .byte 0x67; loop 1b; mov %ecx,%edx",
            2,
            0x10000,
        ),
        // CX = 0 wraps to 0xffff: taken
        (
            "mov $0x30000,%ecx; .byte 0x67; loop 1f; inc %edx; 1: add %ecx,%edx",
            2,
            0x3ffff,
        ),
        (
            "mov $0x10003,%ecx; 1: inc %edx; cmp $2,%edx; .byte 0x67; loopne 1b",
            2,
            2,
        ),
        (
            "mov $0x10003,%ecx; 1: inc %edx; cmp %eax,%eax; .byte 0x67; loope 1b",
            2,
            3,
        ),
        // REP counts CX: zero here, so no iteration (ECX is 0x10000)
        (
            "mov $0x10000,%ecx; .byte 0x67; rep stosb; mov %ecx,%edx",
            2,
            0x10000,
        ),
        (
            "mov $0x10000,%ecx; .byte 0x67; repe cmpsl; mov %ecx,%edx",
            2,
            0x10000,
        ),
    ] {
        let (ie, j) = runs32(body);
        if ie != j.exit || matches!(j.exit, Exit::Fault(_)) || j.cpu.gpr[reg] != want {
            bad.push(format!(
                "{body}: interpreter {ie:?}, JIT {:?} with r{reg} = {:#x} (a CPU: {want:#x})",
                j.exit, j.cpu.gpr[reg]
            ));
        }
    }
    let modes = [
        ("interpreter", Mode::Interp, false),
        ("interpreter helper", Mode::Jit, true),
        ("JIT", Mode::Jit, false),
    ];
    let cfg = |interp_only| Config {
        interp_only,
        ..Config::default()
    };
    // The addresses are SI and DI: in the first 64 KiB, which no Windows process maps, so
    // real code gets an access violation at the 16-bit address (not #UD), with nothing of
    // the instruction done: (body, the offset of the instruction, the fault's address).
    for (body, at, addr) in [
        (
            "mov $0x12340100,%esi; mov $0x56780200,%edi; .byte 0x67; movsb",
            10u64,
            0x100u64,
        ),
        (
            "mov $0x56780200,%edi; mov $0x10002,%ecx; .byte 0x67; rep stosw",
            10,
            0x200,
        ),
        ("mov $0x12340100,%esi; .byte 0x67; lodsl", 5, 0x100),
        (
            "mov $0x56780200,%edi; mov $0x10002,%ecx; .byte 0x67; repne scasb",
            10,
            0x200,
        ),
    ] {
        let code = asm(body, true);
        let st = start(true);
        let rip = window_of(true).code + at;
        let mut first = None;
        // (the plain interpreter cannot take a host fault: its helper under the JIT does)
        for (who, mode, interp_only) in &modes[1..] {
            let e = exec(&code, &st, *mode, cfg(*interp_only));
            let got = (e.exit, e.cpu.rip, e.cpu.fault_addr);
            if got != (Exit::Fault(Fault::PageFault), rip, addr) {
                bad.push(format!(
                    "{body}: {who} {got:x?}, a CPU: a page fault at {rip:#x} for {addr:#x}"
                ));
            }
            let regs = e.cpu.gpr;
            if *first.get_or_insert(regs) != regs {
                bad.push(format!(
                    "{body}: {who} registers {regs:x?}, the helper {first:x?}"
                ));
            }
        }
    }
    // With memory there (a page at 0x8000, where the host allows one): the copies, stores,
    // loads and compares themselves.
    const LOW: usize = 0x8000;
    const LOW_LEN: usize = 0x4000;
    // SAFETY: a fixed anonymous mapping below every range the process uses, unmapped below.
    let low = unsafe {
        libc::mmap(
            LOW as *mut libc::c_void,
            LOW_LEN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    // (Linux refuses it below vm.mmap_min_addr, 64 KiB by default; under qemu-aarch64 a guest
    // base lifts the guest's addresses above that: QEMU_GUEST_BASE=0x100000000)
    let have_low = low as usize == LOW;
    if !have_low {
        eprintln!("no page at {LOW:#x}: the 16-bit string forms' copies were not run");
    }
    // SAFETY: the mapping above, this test's own until it is unmapped.
    let page = || unsafe { std::slice::from_raw_parts_mut(LOW as *mut u8, LOW_LEN) };
    let pre = "mov $0x12348010,%esi; mov $0x56789020,%edi";
    for (inst, want) in [
        // (ESI, EDI, ECX after it, when checked)
        (
            "mov $0xabcd0003,%ecx; .byte 0x67; rep movsb",
            Some((0x1234_8013u64, 0x5678_9023u64, 0xabcd_0000u64)),
        ),
        (".byte 0x67; movsl", Some((0x1234_8014, 0x5678_9024, 7))),
        (
            "std; .byte 0x67; movsw; cld",
            Some((0x1234_800e, 0x5678_901e, 7)),
        ),
        (
            "mov $0x11223344,%eax; mov $0x10004,%ecx; .byte 0x67; rep stosl",
            Some((0x1234_8010, 0x5678_9030, 0x1_0000)),
        ),
        (".byte 0x67; lodsw", Some((0x1234_8012, 0x5678_9020, 7))),
        ("std; .byte 0x67; lodsb; cld", None),
        ("mov $0x10008,%ecx; .byte 0x67; repe cmpsb", None),
        ("mov $0x10008,%ecx; .byte 0x67; repne cmpsw", None),
        (
            "mov 0x8024,%al; mov $0x10010,%ecx; .byte 0x67; repne scasb",
            Some((0x1234_8010, 0x5678_9025, 0x1_000b)),
        ),
        (".byte 0x67; scasl", None),
        // the pointers wrap at 16 bits under their registers' upper halves
        (
            "mov $0x1234bffe,%esi; std; mov $0x10002,%ecx; .byte 0x67; rep lodsb; cld",
            Some((0x1234_bffc, 0x5678_9020, 0x1_0000)),
        ),
    ] {
        if !have_low {
            break;
        }
        let body = format!("{pre}; {inst}");
        let code = asm(&body, true);
        let st = start(true);
        let mut first: Option<(End, Vec<u8>)> = None;
        for (who, mode, interp_only) in modes {
            let e = exec_with(
                &code,
                &st,
                mode,
                cfg(interp_only),
                |_| {
                    for (k, b) in page().iter_mut().enumerate() {
                        *b = (k * 5 + 1) as u8;
                    }
                },
                |_, _| false,
            );
            let mem = page().to_vec();
            if let Some((esi, edi, ecx)) = want {
                let got = (e.cpu.gpr[6], e.cpu.gpr[7], e.cpu.gpr[1]);
                if e.exit != Exit::Boundary(window_of(true).code + code.len() as u64)
                    || got != (esi, edi, ecx)
                {
                    bad.push(format!(
                        "{body}: {who} {:x?} with ESI, EDI, ECX {got:x?} (a CPU: {:x?})",
                        e.exit,
                        (esi, edi, ecx)
                    ));
                }
            }
            match &first {
                None => first = Some((e, mem)),
                Some((i, imem)) => {
                    let mut d = diff(i, &e, FLAGS);
                    if let Some(k) = (0..LOW_LEN).find(|&k| imem[k] != mem[k]) {
                        d += &format!(
                            "  byte {:#x}: interpreter {:#04x} {who} {:#04x}
",
                            LOW + k,
                            imem[k],
                            mem[k]
                        );
                    }
                    if !d.is_empty() {
                        bad.push(format!(
                            "{body}: interpreter vs {who}
{d}"
                        ));
                    }
                }
            }
        }
    }
    if have_low {
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(LOW as *mut libc::c_void, LOW_LEN) };
    }
    assert!(
        bad.is_empty(),
        "{}",
        bad.join(
            "
"
        )
    );
}

/// Item D2: SALC (d6: AL = CF ? 0xff : 0), INTO (ce: a trap when OF is set) and BOUND (62: a
/// fault outside the bounds) are valid 32-bit instructions that both executors raised #UD
/// for. Packers and old 32-bit code use them.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn i386_salc_into_bound() {
    let _g = setup();
    let mut bad = Vec::new();
    for (body, reg, want) in [
        ("stc; .byte 0xd6; movzbl %al,%edx", 2usize, 0xffu64),
        ("clc; .byte 0xd6; movzbl %al,%edx", 2, 0),
        // (AL only, and no flag changes: the carry is still there)
        (
            "mov $0x11223344,%eax; stc; .byte 0xd6; mov %eax,%edx; adc $0,%edx",
            2,
            0x1122_3400,
        ),
        ("xor %edx,%edx; into; inc %edx", 2, 1),
        (
            "movl $0,(%ebx); movl $9,4(%ebx); mov $5,%edx; bound %edx,(%ebx); inc %edx",
            2,
            6,
        ),
        // the bounds themselves are inside; they are signed
        (
            "movl $-3,(%ebx); movl $9,4(%ebx); mov $-3,%edx; bound %edx,(%ebx); mov $9,%edx; \
             bound %edx,(%ebx); inc %edx",
            2,
            10,
        ),
        // 16-bit operands: DX against two words, EDX's upper half ignored
        (
            "movw $-2,(%ebx); movw $7,2(%ebx); mov $0x5ffff,%edx; .byte 0x66; bound %edx,(%ebx); inc %edx",
            2,
            0x6_0000,
        ),
    ] {
        let (ie, j) = runs32(body);
        if ie != j.exit || matches!(j.exit, Exit::Fault(_)) || j.cpu.gpr[reg] != want {
            bad.push(format!(
                "{body}: interpreter {ie:?}, JIT {:?} with r{reg} = {:#x} (a CPU: {want:#x})",
                j.exit, j.cpu.gpr[reg]
            ));
        }
    }
    // the exceptions: (body, the fault, the offset of the context's EIP in the code, EDX there)
    for (body, fault, at, edx) in [
        // #OF is a trap: the context is past INTO (a handler that returns goes on after it)
        (
            "mov $0x7fffffff,%eax; add $1,%eax; mov $1,%edx; into; inc %edx",
            Fault::Overflow,
            14u64,
            1u64,
        ),
        // #BR is a fault: the context is the BOUND itself
        (
            "movl $0,(%ebx); movl $9,4(%ebx); mov $10,%edx; bound %edx,(%ebx); inc %edx",
            Fault::BoundRange,
            18,
            10,
        ),
        (
            "movl $0,(%ebx); movl $9,4(%ebx); mov $-1,%edx; bound %edx,(%ebx); inc %edx",
            Fault::BoundRange,
            18,
            0xffff_ffff,
        ),
    ] {
        let code = asm(body, true);
        let st = start(true);
        let want = (Exit::Fault(fault), window_of(true).code + at, edx);
        for (who, mode, interp_only) in [
            ("interpreter", Mode::Interp, false),
            ("interpreter helper", Mode::Jit, true),
            ("JIT", Mode::Jit, false),
        ] {
            let cfg = Config {
                interp_only,
                ..Config::default()
            };
            let e = exec(&code, &st, mode, cfg);
            let got = (e.exit, e.cpu.rip, e.cpu.gpr[2]);
            if got != want {
                bad.push(format!("{body}: {who} {got:x?}, a CPU {want:x?}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{}",
        bad.join(
            "
"
        )
    );
}

/// Item D3: 64-bit string instructions with the address-size prefix use ESI, EDI and ECX. The
/// decoder refused them (decode.rs: `d.addr32 && !d.m32`), so both executors raised #UD where
/// every CPU runs the instruction. The expected registers and flags are what an AMD EPYC 9004
/// gave for these bodies (15 Nov 2026, the same memory pattern): a register the instruction
/// writes is zero-extended from its 32 bits; one it does not write keeps its upper half, which
/// is every register when REP finds ECX = 0, RCX without REP, RSI in STOS and SCAS and RDI in
/// LODS. The interpreter, its helper under the JIT and the JIT (which sends these forms to
/// the helper) must all give them; LOOP and JRCXZ with the prefix (ECX) are checked beside.
#[test]
fn x64_address_size_prefix_string_forms() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    const HI: u64 = 0xabcd_ef00_0000_0000;
    const DF: u64 = 0x400;
    const ZF: u64 = 0x40;
    // memory below 4 GiB (the i386 window's data), which ESI and EDI can reach
    let lo = testkit::window32().data;
    assert!(lo + 0x8000 < 1 << 32);
    // SAFETY: the i386 window's data region, this test's own under setup()'s lock.
    let low = || unsafe { std::slice::from_raw_parts_mut(lo as *mut u8, 0x8000) };
    let fill = || {
        let m = low();
        for (k, b) in m.iter_mut().enumerate() {
            *b = (k * 7 + 1) as u8;
        }
        m.copy_within(0x2000..0x2004, 0x1000);
        m[0x1004] = 0x77;
        m[0x2004] = 0x78;
    };
    fill();
    let pattern = low().to_vec();
    let modes = [
        ("interpreter", Mode::Interp, false),
        ("interpreter helper", Mode::Jit, true),
        ("JIT", Mode::Jit, false),
    ];
    let cfg = |interp_only| Config {
        interp_only,
        ..Config::default()
    };
    let mut bad = Vec::new();
    // (body, [RAX, RCX, RSI, RDI] before, flags before, the same after, arithmetic flags
    // after, memory after: (offset, bytes))
    type Case<'a> = (
        &'a str,
        [u64; 4],
        u64,
        [u64; 4],
        u64,
        Option<(usize, Vec<u8>)>,
    );
    let p = |off: u64| HI | (lo + off);
    let cases: Vec<Case> = vec![
        // REP with ECX = 0: nothing changes, the upper halves stay. Unverified on Intel:
        // Bochs, which models Intel, clears the upper halves of RSI and RDI even then
        // (string.cc, "always clear upper part of RSI/RDI"); AMD (measured) and QEMU keep
        // them, the SDM is silent, and no software is known to depend on it.
        (
            ".byte 0x67; rep stosb",
            [0x41, HI, p(0), p(0x100)],
            0,
            [0x41, HI, p(0), p(0x100)],
            0,
            Some((0x100, pattern[0x100..0x104].to_vec())),
        ),
        // the audit's body: ECX counts (RCX = 0x1_0000_0002 is two) and zero-extends
        (
            ".byte 0x67; rep stosb",
            [0x41, 0x1_0000_0002, p(0), p(0x100)],
            0,
            [0x41, 0, p(0), lo + 0x102],
            0,
            Some((0x100, vec![0x41, 0x41, pattern[0x102]])),
        ),
        (
            ".byte 0x67; stosb",
            [0x42, HI | 5, p(0), p(0x200)],
            0,
            [0x42, HI | 5, p(0), lo + 0x201],
            0,
            Some((0x200, vec![0x42, pattern[0x201]])),
        ),
        (
            ".byte 0x67; stosb",
            [0x42, HI | 5, p(0), p(0x200)],
            DF,
            [0x42, HI | 5, p(0), lo + 0x1ff],
            0,
            None,
        ),
        (
            ".byte 0x67; rep movsb",
            [0, HI, p(0), p(0x300)],
            0,
            [0, HI, p(0), p(0x300)],
            0,
            Some((0x300, pattern[0x300..0x304].to_vec())),
        ),
        (
            ".byte 0x67; rep movsb",
            [0, HI | 3, p(0), p(0x300)],
            0,
            [0, 0, lo + 3, lo + 0x303],
            0,
            Some((0x300, [&pattern[..3], &pattern[0x303..0x304]].concat())),
        ),
        (
            ".byte 0x67; movsq",
            [0, HI | 3, p(0), p(0x400)],
            0,
            [0, HI | 3, lo + 8, lo + 0x408],
            0,
            Some((0x400, pattern[..8].to_vec())),
        ),
        (
            ".byte 0x67; lodsb",
            [0x1122_3344_5566_7788, HI | 3, p(8), HI | 1],
            0,
            [0x1122_3344_5566_7739, HI | 3, lo + 9, HI | 1],
            0,
            None,
        ),
        (
            ".byte 0x67; rep lodsw",
            [0x1122_3344_5566_7788, HI | 2, p(8), HI | 1],
            0,
            [0x1122_3344_5566_4e47, 0, lo + 12, HI | 1],
            0,
            None,
        ),
        (
            ".byte 0x67; rep lodsw",
            [0x1122_3344_5566_7788, HI, p(8), HI | 1],
            0,
            [0x1122_3344_5566_7788, HI, p(8), HI | 1],
            0,
            None,
        ),
        // the first four bytes match, the fifth is 0x77 against 0x78
        (
            ".byte 0x67; repe cmpsb",
            [0, HI | 9, p(0x1000), p(0x2000)],
            0,
            [0, 4, lo + 0x1005, lo + 0x2005],
            0x095,
            None,
        ),
        (
            ".byte 0x67; repe cmpsb",
            [0, HI, p(0x1000), p(0x2000)],
            ZF,
            [0, HI, p(0x1000), p(0x2000)],
            ZF,
            None,
        ),
        (
            ".byte 0x67; cmpsl",
            [0, HI | 9, p(0x1000), p(0x2000)],
            0,
            [0, HI | 9, lo + 0x1004, lo + 0x2004],
            0x044,
            None,
        ),
        (
            ".byte 0x67; repne scasb",
            [0x78, HI | 40, HI | 1, p(0x2000)],
            0,
            [0x78, 35, HI | 1, lo + 0x2005],
            0x044,
            None,
        ),
        (
            ".byte 0x67; scasq",
            [1, HI | 40, HI | 1, p(0x2000)],
            0,
            [1, HI | 40, HI | 1, lo + 0x2008],
            0x085,
            None,
        ),
        // LOOP and JRCXZ with the prefix: ECX (decoded before; here against the CPU)
        (
            ".byte 0x67; loop 1f; 1: nop",
            [0, HI | 1, 0, 0],
            0,
            [0, 0, 0, 0],
            0,
            None,
        ),
        (
            ".byte 0x67; loop 1f; 1: nop",
            [0, HI, 0, 0],
            0,
            [0, 0xffff_ffff, 0, 0],
            0,
            None,
        ),
        (
            "mov $1,%eax; .byte 0x67; jrcxz 1f; mov $2,%eax; 1: nop",
            [0, HI, 0, 0],
            0,
            [1, HI, 0, 0],
            0,
            None,
        ),
        (
            "mov $1,%eax; .byte 0x67; jrcxz 1f; mov $2,%eax; 1: nop",
            [0, 1, 0, 0],
            0,
            [2, 1, 0, 0],
            0,
            None,
        ),
    ];
    for (body, before, fl_in, after, fl_out, mem) in &cases {
        let code = asm(body, false);
        let mut st = start(false);
        for (r, v) in [0usize, 1, 6, 7].into_iter().zip(before) {
            st.gpr[r] = *v;
        }
        st.rflags |= fl_in;
        for (who, mode, interp_only) in modes {
            fill();
            let e = exec(&code, &st, mode, cfg(interp_only));
            let got = [0usize, 1, 6, 7].map(|r| e.cpu.gpr[r]);
            let got_mem = mem.as_ref().map(|(o, b)| low()[*o..*o + b.len()].to_vec());
            if matches!(e.exit, Exit::Fault(_))
                || got != *after
                || e.cpu.rflags() & ARITH != *fl_out
                || got_mem.as_ref() != mem.as_ref().map(|m| &m.1)
            {
                bad.push(format!(
                    "{body} from {before:x?}: {who} {:?} rax/rcx/rsi/rdi {got:x?} flags {:#x} memory {got_mem:x?}\n  \
                     a CPU: {after:x?} flags {fl_out:#x} memory {:x?}",
                    e.exit,
                    e.cpu.rflags() & ARITH,
                    mem.as_ref().map(|m| &m.1)
                ));
            }
        }
    }
    // The address is EDI alone: with nothing mapped there the fault is at the 32-bit address
    // and the instruction did nothing. (The audit's first body kept the start state's RDI, a
    // window address above 4 GiB, so a CPU faults there too.)
    for (body, at) in [
        (
            "mov $0x100000002,%rcx; .byte 0x67; rep stosb; mov %rcx,%rdx",
            10u64,
        ),
        (".byte 0x67; movsl", 0),
    ] {
        let code = asm(body, false);
        let mut st = start(false);
        (st.gpr[6], st.gpr[7]) = (p(0), HI | 0x1_0100);
        let rip = window_of(false).code + at;
        let mut first = None;
        // (the plain interpreter cannot take a host fault: its helper under the JIT does)
        for (who, mode, interp_only) in &modes[1..] {
            let e = exec(&code, &st, *mode, cfg(*interp_only));
            let got = (e.exit, e.cpu.rip, e.cpu.fault_addr);
            if got != (Exit::Fault(Fault::PageFault), rip, 0x1_0100) {
                bad.push(format!(
                    "{body}: {who} {got:x?}, a CPU: a page fault at {rip:#x} for 0x10100"
                ));
            }
            let regs = [1usize, 6, 7].map(|r| e.cpu.gpr[r]);
            if regs[1..] != [p(0), HI | 0x1_0100] || *first.get_or_insert(regs) != regs {
                bad.push(format!("{body}: {who} rcx/rsi/rdi at the fault {regs:x?}"));
            }
        }
    }
    // A fault in the middle of a REP: 0x40 bytes whose destination runs into
    // a protected page after 16. The registers are the faulting iteration's (written, so
    // zero-extended), and the instruction completes once the handler gives the page back.
    let code = asm(".byte 0x67; rep movsb", false);
    let mut st = start(false);
    // (a host page: 16 KiB on Apple Silicon macOS)
    // SAFETY: plain libc query.
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let hole = lo + 0x4000;
    (st.gpr[1], st.gpr[6], st.gpr[7]) = (HI | 0x40, p(0x800), HI | (hole - 16));
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    for (who, mode, interp_only) in &modes[1..] {
        fill();
        protect(hole, ps, libc::PROT_NONE);
        let mut at_fault = None;
        let e = exec_with(
            &code,
            &st,
            *mode,
            cfg(*interp_only),
            |_| {},
            |cpu, f| {
                at_fault = Some((f, cpu.fault_addr, [1usize, 6, 7].map(|r| cpu.gpr[r])));
                protect(hole, ps, rw);
                f == Fault::PageFault
            },
        );
        protect(hole, ps, rw);
        let done = [1usize, 6, 7].map(|r| e.cpu.gpr[r]);
        if at_fault != Some((Fault::PageFault, hole, [0x30, lo + 0x810, hole]))
            || done != [0, lo + 0x840, hole + 0x30]
            || low()[0x4000 - 16..0x4030] != pattern[0x800..0x840]
        {
            bad.push(format!(
                "rep movsb into a hole: {who} at the fault {at_fault:x?}, then {:x?} rcx/rsi/rdi {done:x?}",
                e.exit
            ));
        }
    }
    // Single-stepped (TF, set again by the handler after each trap, which clears it): the same
    // registers, and the instruction traps once per iteration.
    let code = asm(".byte 0x67; rep movsb", false);
    let mut st = start(false);
    (st.gpr[1], st.gpr[6], st.gpr[7]) = (HI | 3, p(0), p(0x300));
    st.rflags |= 0x100;
    for (who, mode, interp_only) in modes {
        fill();
        let mut traps = 0;
        let e = exec_with(
            &code,
            &st,
            mode,
            cfg(interp_only),
            |_| {},
            |cpu, f| {
                traps += (f == Fault::SingleStep) as u32;
                cpu.set_rflags(cpu.rflags() | 0x100);
                f == Fault::SingleStep
            },
        );
        let got = [1usize, 6, 7].map(|r| e.cpu.gpr[r]);
        if got != [0, lo + 3, lo + 0x303] || traps != 3 || low()[0x300..0x303] != pattern[..3] {
            bad.push(format!(
                "single-stepped rep movsb: {who} {:?} rcx/rsi/rdi {got:x?} after {traps} traps (a CPU: [0, {:#x}, {:#x}], 3)",
                e.exit,
                lo + 3,
                lo + 0x303
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Item SEG: a string instruction's source, DS:rSI, takes an FS or
/// GS override; the destination, ES:rDI, takes none. The decoder dropped the prefix, so
/// `lods %gs:(%rsi)` (a known way to read the TEB or PEB) read [rsi]. Each body runs with the
/// source pointer an offset from the segment's base and must end as the same body without
/// the prefix does from the flat address (RSI apart, which stays an offset); without the
/// fix every body faults reading the bare offset. STOS and SCAS, with no DS:rSI operand,
/// must ignore the prefix. With the address-size prefix the base is added after the pointer
/// is truncated. Both modes; the interpreter, its helper under the JIT and the JIT (which
/// sends these forms to the helper); single-stepped too.
#[test]
fn string_sources_take_fs_and_gs_overrides() {
    let _g = setup();
    let modes = [
        ("interpreter", Mode::Interp, false),
        ("interpreter helper", Mode::Jit, true),
        ("JIT", Mode::Jit, false),
    ];
    let cfg = |interp_only| Config {
        interp_only,
        ..Config::default()
    };
    const OFF: u64 = 0x48;
    let mut bad = Vec::new();
    for &bits32 in testkit::guest_widths() {
        let w = window_of(bits32);
        let seg = [w.data + 0x5000, w.data + 0x6000];
        // (before, the prefix byte, the instruction, after, whether it has a DS:rSI source)
        let mut bodies = vec![
            ("nop", 0x64, "lodsb", "nop", true),
            ("nop", 0x65, "lodsl", "nop", true),
            ("nop", 0x65, "movsb", "nop", true),
            ("nop", 0x64, "movsl", "nop", true),
            ("mov $5,%ecx", 0x64, "rep movsl", "nop", true),
            ("mov $5,%ecx; std", 0x65, "rep movsb", "cld", true),
            ("nop", 0x64, "cmpsb", "nop", true),
            ("mov $8,%ecx", 0x65, "repe cmpsb", "nop", true),
            ("mov $8,%ecx", 0x64, "repne cmpsl", "nop", true),
            ("mov $0,%ecx", 0x65, "rep movsb", "nop", true),
            ("nop", 0x64, "stosb", "nop", false),
            ("mov $3,%ecx", 0x65, "rep stosl", "nop", false),
            ("nop", 0x65, "scasb", "nop", false),
        ];
        if !bits32 {
            bodies.push(("nop", 0x65, "lodsq", "nop", true));
            bodies.push(("mov $3,%ecx", 0x65, "rep movsq", "nop", true));
        }
        for (pre, prefix, ins, post, src) in bodies {
            let base = if src {
                seg[(prefix == 0x65) as usize]
            } else {
                0
            };
            let name = format!(
                "{} {} {ins}",
                if bits32 { "i386" } else { "x64" },
                if prefix == 0x64 { "fs" } else { "gs" }
            );
            // the flat form from the flat address, in the interpreter
            let mut st = start(bits32);
            st.gpr[6] = if src { base + OFF } else { st.gpr[6] };
            let flat = exec(
                &asm(&format!("{pre}; {ins}; {post}"), bits32),
                &st,
                Mode::Interp,
                cfg(false),
            );
            assert_eq!(
                flat.exit,
                Exit::Boundary(flat.cpu.rip),
                "{name}: the flat form"
            );
            let code = asm(&format!("{pre}; .byte {prefix:#x}; {ins}; {post}"), bits32);
            st.seg = seg;
            st.gpr[6] = if src { OFF } else { st.gpr[6] };
            for (who, mode, interp_only) in modes {
                let mut e = exec(&code, &st, mode, cfg(interp_only));
                e.cpu.gpr[6] = e.cpu.gpr[6].wrapping_add(base);
                // (one byte longer: the end is the end)
                if e.exit == Exit::Boundary(w.code + code.len() as u64) {
                    e.exit = flat.exit;
                }
                e.cpu.rip = flat.cpu.rip;
                [e.cpu.fs_base, e.cpu.gs_base] = [0; 2];
                let d = diff(&flat, &e, FLAGS);
                if !d.is_empty() {
                    bad.push(format!("{name}, {who} against the flat form:\n{d}"));
                }
            }
        }
        // With the address-size prefix: the pointer is ESI (64-bit code) or SI (32-bit code),
        // upper part ignored, and the base is added to that.
        let (hi, keep) = if bits32 {
            (0xabcd_0000u64, 0xabcd_0000u64)
        } else {
            (0xabcd_ef00_0000_0000u64, 0)
        };
        let code = asm(".byte 0x65, 0x67; lodsl", bits32);
        let mut st = start(bits32);
        st.seg = seg;
        st.gpr[6] = hi | OFF;
        let at = (0x6000 + OFF) as usize;
        let want = u32::from_le_bytes(st.data[at..at + 4].try_into().unwrap()) as u64;
        for (who, mode, interp_only) in modes {
            let e = exec(&code, &st, mode, cfg(interp_only));
            let got = (e.exit, e.cpu.gpr[0], e.cpu.gpr[6]);
            if got != (Exit::Boundary(e.cpu.rip), want, keep | (OFF + 4)) {
                bad.push(format!(
                    "{} gs 67 lodsl, {who}: {got:x?}, want eax {want:#x} rsi {:#x}",
                    if bits32 { "i386" } else { "x64" },
                    keep | (OFF + 4)
                ));
            }
        }
        // Single-stepped (TF, set again by the handler after each trap): a trap per iteration,
        // each iteration's source under the override.
        let code = asm(".byte 0x65; rep movsb", bits32);
        let mut st = start(bits32);
        st.seg = seg;
        (st.gpr[1], st.gpr[6]) = (3, OFF);
        st.rflags |= 0x100;
        let (to, from) = ((st.gpr[7] - w.data) as usize, (0x6000 + OFF) as usize);
        for (who, mode, interp_only) in modes {
            let mut traps = 0;
            let e = exec_with(
                &code,
                &st,
                mode,
                cfg(interp_only),
                |_| {},
                |cpu, f| {
                    traps += (f == Fault::SingleStep) as u32;
                    cpu.set_rflags(cpu.rflags() | 0x100);
                    f == Fault::SingleStep
                },
            );
            let got = [1usize, 6, 7].map(|r| e.cpu.gpr[r]);
            if got != [0, OFF + 3, st.gpr[7] + 3]
                || traps != 3
                || e.data[to..to + 3] != st.data[from..from + 3]
            {
                bad.push(format!(
                    "{} single-stepped gs rep movsb, {who}: {:x?} rcx/rsi/rdi {got:x?} after {traps} traps, copied {:x?} (source {:x?})",
                    if bits32 { "i386" } else { "x64" },
                    e.exit,
                    &e.data[to..to + 3],
                    &st.data[from..from + 3]
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The 64-bit window's data region, or (for the address-size prefix, which reads ESI and EDI)
/// the i386 window's below 4 GiB (where the window below 4 GiB can be mapped, on macOS in the
/// signed runner).
fn movs_base(addr32: bool) -> u64 {
    if addr32 {
        testkit::window32().data
    } else {
        testkit::window().data
    }
}

/// The inaccessible part of the data region of a `Movs` case: its last 0x4000 bytes.
const MOVS_HOLE: u64 = 0xc000;

/// The prefix a `Movs` case puts before `rep movs`.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pre {
    Flat,
    /// GS override on the source: RSI is an offset from the GS base.
    Gs,
    /// Address-size prefix: ESI, EDI and ECX.
    Addr32,
}

/// One forward REP MOVS: `count` elements of `size` bytes from `src` to `dst`, both effective
/// addresses as offsets into a 0x10000-byte data region; with `hole` its last 0x4000 bytes are
/// inaccessible until the guest's fault handler (the test) gives them back.
#[derive(Clone, Copy)]
struct Movs {
    pre: Pre,
    size: u64,
    count: u64,
    src: u64,
    dst: u64,
    hole: bool,
}

impl Movs {
    fn new(pre: Pre, size: u64, src: u64, dst: u64) -> Movs {
        Movs {
            pre,
            size,
            count: 0x400 / size,
            src,
            dst,
            hole: false,
        }
    }

    fn in_hole(self) -> Movs {
        Movs { hole: true, ..self }
    }

    /// The iteration x86 takes the page fault in (the source is read before the destination is
    /// written), None when no element touches the hole.
    fn first_fault(&self) -> Option<u64> {
        let inside = |a: u64| a < MOVS_HOLE + 0x4000 && a + self.size > MOVS_HOLE;
        let elem = |k: u64| inside(self.src + k * self.size) || inside(self.dst + k * self.size);
        self.hole
            .then(|| (0..self.count).find(|&k| elem(k)))
            .flatten()
    }

    /// x86's REP MOVS on `mem`: the first `done` elements, one at a time, each read and then
    /// written, so an overlapping destination sees what earlier elements stored.
    fn model(&self, mem: &mut [u8], done: u64) {
        let n = self.size as usize;
        for k in 0..done {
            let (s, d) = (
                (self.src + k * self.size) as usize,
                (self.dst + k * self.size) as usize,
            );
            mem.copy_within(s..s + n, d);
        }
    }

    fn name(&self) -> String {
        format!(
            "{:?} rep movs size {} count {:#x} src {:#x} dst {:#x}{}",
            self.pre,
            self.size,
            self.count,
            self.src,
            self.dst,
            if self.hole { " with a hole" } else { "" }
        )
    }
}

/// `m` in the interpreter helper and the JIT (and, without a hole, the plain interpreter,
/// which takes no host fault) on patterned memory; the handler gives the hole back at the first
/// page fault and the instruction restarts. What x86 does, as the model and a real CPU (an AMD
/// EPYC 9004, 25 such cases) agree: at the fault RCX, RSI
/// and RDI are the faulting iteration's and memory holds the elements before it; at the end
/// the copy is what one element at a time gives. The failures, one line each.
fn movs_check(m: &Movs) -> Vec<String> {
    let base = movs_base(m.pre == Pre::Addr32);
    let body = format!(
        "{}rep movs{}",
        match m.pre {
            Pre::Flat => "",
            Pre::Gs => ".byte 0x65; ",
            Pre::Addr32 => ".byte 0x67; ",
        },
        match m.size {
            1 => 'b',
            2 => 'w',
            4 => 'l',
            _ => 'q',
        }
    );
    let code = asm(&body, false);
    let mut st = start(false);
    st.data = Vec::new();
    st.seg = [0, if m.pre == Pre::Gs { base + 0x100 } else { 0 }];
    let src_reg = if m.pre == Pre::Gs {
        m.src - 0x100
    } else {
        base + m.src
    };
    let dst_reg = base + m.dst;
    (st.gpr[1], st.gpr[6], st.gpr[7]) = (m.count, src_reg, dst_reg);
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: the data region of a window, this test's own under setup()'s lock; read only
    // while the hole is accessible.
    let mem = || unsafe { std::slice::from_raw_parts_mut(base as *mut u8, 0x10000) };
    let pattern: Vec<u8> = (0..0x10000u32).map(|k| (k * 7 + 3) as u8).collect();
    let first = m.first_fault();
    let mut at_fault = pattern.clone();
    m.model(&mut at_fault, first.unwrap_or(0));
    let mut done = pattern.clone();
    m.model(&mut done, m.count);
    let helper = ("interpreter helper", Mode::Jit, true);
    let jit = ("JIT", Mode::Jit, false);
    let modes = if m.hole {
        vec![helper, jit]
    } else {
        vec![("interpreter", Mode::Interp, false), helper, jit]
    };
    let mut bad = Vec::new();
    for (who, mode, interp_only) in modes {
        mem().copy_from_slice(&pattern);
        if m.hole {
            protect(base + MOVS_HOLE, 0x4000, libc::PROT_NONE);
        }
        let mut seen = None;
        let e = exec_with(
            &code,
            &st,
            mode,
            Config {
                interp_only,
                ..Config::default()
            },
            |_| {},
            |cpu, f| {
                if seen.is_some() || f != Fault::PageFault {
                    return false;
                }
                protect(base + MOVS_HOLE, 0x4000, rw);
                seen = Some((
                    cpu.fault_addr,
                    [1usize, 6, 7].map(|r| cpu.gpr[r]),
                    mem().to_vec(),
                ));
                true
            },
        );
        protect(base + MOVS_HOLE, 0x4000, rw);
        let regs = [1usize, 6, 7].map(|r| e.cpu.gpr[r]);
        let mut why = String::new();
        match (first, &seen) {
            (None, None) => {}
            (None, Some(s)) => why += &format!(" an unexpected fault at {:#x};", s.0),
            (Some(_), None) => why += " no fault;",
            (Some(k), Some((addr, r, snap))) => {
                let want = [m.count - k, src_reg + k * m.size, dst_reg + k * m.size];
                if *r != want {
                    why += &format!(
                        " rcx/rsi/rdi at the fault {r:x?}, x86 {want:x?} (the start's: {:x?});",
                        [m.count, src_reg, dst_reg]
                    );
                }
                if !(base + MOVS_HOLE - 7..base + MOVS_HOLE + 0x4000).contains(addr) {
                    why += &format!(" fault address {addr:#x} outside the hole;");
                }
                if let Some(o) = (0..0x10000).find(|&o| snap[o] != at_fault[o]) {
                    why += &format!(
                        " memory at the fault differs at {o:#x}: {:#04x}, x86 {:#04x};",
                        snap[o], at_fault[o]
                    );
                }
            }
        }
        let want = [0, src_reg + m.count * m.size, dst_reg + m.count * m.size];
        if e.exit != Exit::Boundary(e.cpu.rip) || regs != want {
            why += &format!(
                " {:x?}, rcx/rsi/rdi at the end {regs:x?}, x86 {want:x?};",
                e.exit
            );
        }
        if let Some(o) = (0..0x10000).find(|&o| mem()[o] != done[o]) {
            why += &format!(
                " memory at the end differs at {o:#x}: {:#04x}, x86 {:#04x};",
                mem()[o],
                done[o]
            );
        }
        if !why.is_empty() {
            bad.push(format!("{}, {who}:{why}", m.name()));
        }
    }
    bad
}

/// A REP MOVS that faults in the middle of the copy. The interpreter's bulk copy
/// (the interpreter helper under the JIT, without a prefix or with an FS or GS override; the
/// JIT runs a plain REP MOVS inline) moved the registers only at the end, so the fault showed
/// the start values of RCX, RSI and RDI where a CPU shows the faulting iteration's. Each size,
/// the destination and the source running into the hole after 0x200 bytes, a source element
/// that straddles the hole, with a GS override and with the address-size prefix (a
/// per-element loop, which already was exact); after the handler gives the page back the copy
/// completes. Copies over several pages that no fault interrupts, from and to offsets that put
/// elements across page boundaries, ride along.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn rep_movs_faults_in_the_middle_of_a_copy() {
    let _g = setup();
    let pres: &[Pre] = if testkit::skip_i386() {
        &[Pre::Flat, Pre::Gs]
    } else {
        &[Pre::Flat, Pre::Gs, Pre::Addr32]
    };
    let mut cases = Vec::new();
    for &pre in pres {
        for size in [1, 2, 4, 8] {
            if pre != Pre::Flat && size == 2 {
                continue;
            }
            cases.push(Movs::new(pre, size, 0x2000, MOVS_HOLE - 0x200).in_hole());
            cases.push(Movs::new(pre, size, MOVS_HOLE - 0x200, 0x2000).in_hole());
        }
    }
    // the source's element 0x7f straddles the hole's first byte, the destination is clear of it
    cases.push(Movs::new(Pre::Flat, 4, MOVS_HOLE - 0x1fe, 0x2000).in_hole());
    cases.push(Movs::new(Pre::Gs, 8, MOVS_HOLE - 0x1fd, 0x2000).in_hole());
    // 4 KiB host pages here, 16 KiB on a Mac: both boundaries have elements across them
    for &pre in pres {
        for size in [1, 2, 4, 8] {
            for (src, dst) in [(0x2ffd, 0x6003), (0x3ffd, 0x7ff1), (0x2000, 0x8000)] {
                cases.push(Movs {
                    count: 0x2000 / size,
                    ..Movs::new(pre, size, src, dst)
                });
            }
        }
    }
    let bad: Vec<String> = cases.iter().flat_map(movs_check).collect();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Forward REP MOVS over overlapping ranges, in both directions: destination
/// below the source by less than the length (a memmove, which x86 gives) and above it (the
/// pattern fill, where each element reads what the one before stored). The interpreter's bulk
/// copy was taken for the first, and a fault in its middle restarted from the start registers
/// over bytes already shifted: memory was wrong at the end. Without a fault in all three
/// executors, and with the overlapped range running into the hole after 0x200 bytes (the
/// handler gives the page back and the copy continues) in the helper and the JIT. A GS
/// override and the address-size prefix take the interpreter in the JIT too.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn rep_movs_over_overlapping_ranges() {
    let _g = setup();
    let pres: &[Pre] = if testkit::skip_i386() {
        &[Pre::Flat, Pre::Gs]
    } else {
        &[Pre::Flat, Pre::Gs, Pre::Addr32]
    };
    let mut cases = Vec::new();
    for &pre in pres {
        for size in [1, 2, 4, 8] {
            let mut deltas = vec![1];
            if size > 1 {
                deltas.push(size);
            }
            for d in deltas {
                cases.push(Movs::new(pre, size, 0x2000, 0x2000 - d));
                cases.push(Movs::new(pre, size, 0x2000, 0x2000 + d));
                // the overlapped range runs into the hole after 0x200 bytes: the source for
                // the first, the destination for the second
                cases
                    .push(Movs::new(pre, size, MOVS_HOLE - 0x200, MOVS_HOLE - 0x200 - d).in_hole());
                cases
                    .push(Movs::new(pre, size, MOVS_HOLE - 0x200 - d, MOVS_HOLE - 0x200).in_hole());
            }
        }
    }
    let bad: Vec<String> = cases.iter().flat_map(movs_check).collect();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Disproved: results software relies on although the manuals call them undefined or leave
/// them to the reader: BSF/BSR of zero leave the whole destination (also with a 32-bit
/// operand), XCHG EAX,EAX encoded as 87 c0 zero-extends where 90 does not, CMOV with a false
/// condition zero-extends and still reads its memory operand, PUSH RSP stores the old value
/// and POP [RSP+8] uses the new one, forward overlapping REP MOVSB replicates bytes, and the
/// shift and rotate families agree on every count the sweep tried (see the report).
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn relied_on_edge_semantics() {
    all_same(
        &[
            "mov $-2,%rax; xor %edx,%edx; bsf %edx,%eax; mov $-3,%r8; bsr %rdx,%r8; mov $-4,%r9; bsf %dx,%r9w; setz %cl; xor %esi,%esi",
            "mov $-1,%rax; .byte 0x87, 0xc0; mov $-1,%rdx; .byte 0x90; mov $-1,%r8; .byte 0x41, 0x90",
            "mov $-1,%r8; cmp %rax,%rax; cmovne %ebx,%r8d; cmovb (%rbx),%r9",
            "push %rsp; pop %r8; push %rax; push %rcx; pop 8(%rsp); pop %r9; mov %rsp,%r10",
            "lea 1(%rsi),%rdi; mov $40,%ecx; rep movsb; lea 0x100(%rbx),%rsi; lea 8(%rsi),%rdi; mov $9,%ecx; rep movsq",
            "std; lea 0x40(%rsi),%rsi; lea -1(%rsi),%rdi; mov $20,%ecx; rep movsb; cld",
            "mov $0x8000000000000000,%rax; mov $-1,%rcx; cqo; mov $-1,%r8; mov $0x80,%al; cbw; cwde; cdqe; mul %cl; imul %ecx,%ecx",
        ],
        false,
    );
}

/// Disproved: i386 effective addresses wrap at 4 GiB (negative indexes and displacements in
/// zero-extended registers), the ID and AC flags toggle through PUSHF/POPF (the CPUID and
/// 486 detection of old start-up code), and prefix forms compilers and assemblers emit
/// (ENDBR64, REP RET, BND RET and CALL, NOTRACK JMP, long NOPs, segment prefixes as branch
/// hints, REX.W with 66) run as on a CPU.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn wraparound_eflags_bits_and_prefix_forms() {
    all_same(
        &[
            "mov $-1,%esi; mov 4(%ebx,%esi,4),%eax; mov $-8,%ecx; mov 8(%ebx,%ecx),%edx; lea -1(%esi,%esi),%edi; \
             mov %ebx,%ebp; add $0x7fffffff,%ebp; mov -0x7fffffff(%ebp),%ecx; mov 0x80000001(%ebp),%esi; \
             mov $-4,%ebp; lea 4(%ebx,%ebp),%esp; pop %ebp; lea 0x100(%ebx),%esp",
            "pushfl; pop %eax; mov %eax,%ecx; xor $0x240000,%eax; push %eax; popfl; pushfl; pop %edx; xor %ecx,%edx; \
             push %ecx; popfl",
        ],
        true,
    );
    all_same(
        &[
            ".byte 0xf3, 0x0f, 0x1e, 0xfa; call 2f; jmp 3f; 2: .byte 0xf3, 0xc3; 3: call 4f; jmp 5f; 4: .byte 0xf2, 0xc3; \
             5: lea 6f(%rip),%rax; .byte 0x3e, 0xff, 0xe0; ud2; 6: .byte 0xf2, 0xe8, 0, 0, 0, 0; pop %rdx; sub %rax,%rdx",
            ".byte 0x66, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0; cmp %rbx,%rax; .byte 0x3e, 0x72, 0x02; mov $1,%dl; \
             .byte 0x48, 0x90; .byte 0x66, 0x48, 0x0f, 0x6e, 0xc0; .byte 0x26, 0x8b, 0x0b; .byte 0xf3, 0x90; \
             .byte 0x66, 0x90; .byte 0x40, 0x88, 0xe6; .byte 0x2e, 0x36, 0x48, 0x01, 0xc8",
        ],
        false,
    );
    let _g = setup();
    let code = asm(
        "pushfq; pop %rax; mov %rax,%rcx; xor $0x240000,%rax; push %rax; popfq; pushfq; pop %rdx; xor %rcx,%rdx; push %rcx; popfq",
        false,
    );
    let st = start(false);
    let i = exec(&code, &st, Mode::Interp, Config::default());
    let j = exec(&code, &st, Mode::Jit, Config::default());
    assert_eq!(
        (i.cpu.gpr[2], j.cpu.gpr[2]),
        (0x240000, 0x240000),
        "ID and AC toggle"
    );
}

/// Disproved: FILD/FISTP of 64-bit integers move every bit pattern unchanged, several values
/// on the stack at once and under 53-bit precision (memory-copy routines move
/// 8 bytes at a time this way).
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn x87_integer_moves_are_exact() {
    let _g = setup();
    let vals = [
        u64::MAX,
        0x8000_0000_0000_0001,
        0x7fff_ffff_ffff_ffff,
        0x0123_4567_89ab_cdef,
    ];
    for bits32 in [false, true] {
        let (si, bx) = if bits32 {
            ("%esi", "%ebx")
        } else {
            ("%rsi", "%rbx")
        };
        let body = format!(
            "movw $0x27f,({bx}); fldcw ({bx}); fildll ({si}); fildll 8({si}); fildll 16({si}); fildll 24({si}); \
             fistpll 24({bx}); fistpll 16({bx}); fistpll 8({bx}); fistpll ({bx}); fnstsw %ax"
        );
        let code = asm(&body, bits32);
        let mut st = start(bits32);
        for (k, v) in vals.iter().enumerate() {
            st.data[0x2000 + 8 * k..0x2008 + 8 * k].copy_from_slice(&v.to_le_bytes());
        }
        let i = exec(&code, &st, Mode::Interp, Config::default());
        let j = exec(&code, &st, Mode::Jit, Config::default());
        let d = diff(&i, &j, FLAGS);
        assert!(d.is_empty(), "{body}\n{d}");
        assert_eq!(
            j.data[0x1000..0x1020],
            st.data[0x2000..0x2020],
            "{body}: the bytes moved"
        );
    }
}

/// Item D4: an SSE exception the guest unmasked (MXCSR 0x1d80: the zero-divide mask cleared;
/// some runtimes run with invalid, zero-divide and overflow unmasked and turn the trap into
/// a language exception) is #XM at the instruction in both executors with
/// `Config::fp_exceptions` on: XMM0 and EFLAGS as before it, MXCSR 0x1d84 (a CPU's,
/// tests/fp_exceptions.rs). The JIT leaves generated code at the LDMXCSR (D4 M4); before,
/// it divided on and reached the end.
#[test]
fn unmasked_fp_exceptions_trap() {
    let _g = setup();
    let mut bad = Vec::new();
    for &bits32 in testkit::guest_widths() {
        let bx = if bits32 { "%ebx" } else { "%rbx" };
        let pre = format!(
            "movl $0x1d80,({bx}); ldmxcsr ({bx}); mov $1,%eax; cvtsi2ss %eax,%xmm0; xorps %xmm1,%xmm1"
        );
        let body = format!("{pre}; divss %xmm1,%xmm0; nop");
        let code = asm(&body, bits32);
        let at = window_of(bits32).code + asm(&pre, bits32).len() as u64;
        let st = start(bits32);
        let cfg = Config {
            fp_exceptions: Switch::Interp,
            ..Config::default()
        };
        let i = exec(&code, &st, Mode::Interp, cfg);
        let j = exec(&code, &st, Mode::Jit, cfg);
        let d = diff(&i, &j, FLAGS);
        let want = (
            Exit::Fault(Fault::SimdFp),
            at,
            0x1d84,
            [0x3f80_0000, 0],
            st.rflags & FLAGS,
        );
        for (who, e) in [("interpreter", &i), ("JIT", &j)] {
            let got = (
                e.exit,
                e.cpu.rip,
                e.cpu.mxcsr,
                e.cpu.xmm[0],
                e.cpu.rflags() & FLAGS,
            );
            if got != want {
                bad.push(format!("{body} ({who}): {got:x?}, a CPU: {want:x?}"));
            }
        }
        if !d.is_empty() {
            bad.push(format!("{body}:\n{d}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Item D4, x87: an x87 exception the guest unmasked (control word 0x37b) is #MF at the next
/// waiting instruction (the FWAIT). The JIT's part (generated code is left when the flag
/// becomes pending) is in tests/fp_mode.rs; the delivery is the interpreter's (D4 M3).
#[test]
#[ignore = "audit: D4 M3 delivers #MF at the waiting instruction (the interpreter's x87 part)"]
fn unmasked_x87_exceptions_trap() {
    let _g = setup();
    let body = "movw $0x37b,(%rbx); fldcw (%rbx); fld1; fdivl 8(%rbx); fwait; nop";
    let code = asm(body, false);
    let mut st = start(false);
    st.data[0x1008..0x1010].fill(0);
    let cfg = Config {
        fp_exceptions: Switch::Interp,
        ..Config::default()
    };
    let i = exec(&code, &st, Mode::Interp, cfg);
    let j = exec(&code, &st, Mode::Jit, cfg);
    assert_eq!(
        (i.exit, j.exit),
        (Exit::Fault(Fault::X87Fp), Exit::Fault(Fault::X87Fp)),
        "{body}"
    );
}

// ---------------------------------------------------------------------------------------------
// Native bindings (i386)
// ---------------------------------------------------------------------------------------------

/// A bound native function that declines every call: the x86 body runs.
unsafe extern "C" fn declines(_: *mut CpuState, _: u64, _: u64, _: u64, _: u64) -> NativeRet {
    NativeRet::decline()
}

/// Item N1: an x87 zone (FPCR at the x87 default while a block's x87 code runs) stayed open
/// across an i386 call translated as a direct native call (translate.rs: the zone is closed
/// before a call only under call_cont). When the native function declined, the callee's x86
/// body ran inside the caller's zone: its SSE code rounded to nearest instead of by MXCSR
/// (RC = toward zero here: 1/3 = 0x3eaaaaaa, the JIT gave 0x3eaaaaab), and a callee with x87
/// code of its own closed the zone under the caller's remaining x87 code.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "checked on Linux under qemu-aarch64 only"
)]
fn x87_zone_across_a_declined_native_call() {
    let _g = setup();
    let mut bad = Vec::new();
    for (caller, callee) in [
        // SSE code in the callee
        ("fstp %st(0)", "divss 4(%ebx),%xmm0"),
        // x87 arithmetic in the caller after the call
        ("fdivl 8(%ebx); fstpl 16(%ebx)", "divss 4(%ebx),%xmm0"),
        // a zone of the callee's own, then the caller's x87 code
        (
            "fdivl 8(%ebx); fstpl 16(%ebx)",
            "fldl 8(%ebx); fsqrt; fstpl 24(%ebx); divss 4(%ebx),%xmm0",
        ),
        // the call's result used by the caller's x87 code
        (
            "movss %xmm0,32(%ebx); fadds 32(%ebx); fstpl 16(%ebx)",
            "divss 4(%ebx),%xmm0",
        ),
    ] {
        let body = format!(
            "mov $3,%ecx; 1: fld1; call Lf; {caller}; dec %ecx; jnz 1b; jmp 7f; .p2align 6; \
             nop; nop; nop; nop; nop; Lf: movss (%ebx),%xmm0; {callee}; ret; 7: nop"
        );
        let code = asm(&body, true);
        let f = code
            .windows(4)
            .position(|b| b == [0xf3, 0x0f, 0x10, 0x03])
            .expect("Lf") as u64;
        let lo = (f - WINDOW_PRE) as usize;
        let head = u128::from_le_bytes(code[lo..lo + 16].try_into().unwrap());
        let mut st = start(true);
        st.mxcsr = 0x7f80;
        st.data[0x1000..0x1004].copy_from_slice(&1.0f32.to_le_bytes());
        st.data[0x1004..0x1008].copy_from_slice(&3.0f32.to_le_bytes());
        st.data[0x1008..0x1010].copy_from_slice(&10.0f64.to_le_bytes());
        let w = window_of(true);
        let i = exec(&code, &st, Mode::Interp, Config::default());
        let j = exec_with(
            &code,
            &st,
            Mode::Jit,
            Config::default(),
            |emu| {
                let nb = NativeBind {
                    f: Some(declines),
                    ctx: 0,
                    intrinsic: Intrinsic::None,
                    leaf: false,
                    head,
                    keep: u128::MAX,
                    aux: 0,
                    thunk: 0,
                    thunk_expect: 0,
                    stable_id: 0,
                };
                assert!(emu.bind_native(w.code + f, nb));
            },
            |_, _| false,
        );
        let d = diff(&i, &j, FLAGS);
        if !d.is_empty() {
            bad.push(format!(
                "{body}
{d}"
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "interpreter vs JIT:
{}",
        bad.join(
            "
"
        )
    );
}
