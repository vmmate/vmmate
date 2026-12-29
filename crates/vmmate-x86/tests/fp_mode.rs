//! Generated code and the float-exception mode (audit D4 M4): with
//! `Config::fp_exceptions` on, generated code is left wherever the mode can change (LDMXCSR and
//! FLDCW through their FP_STEP exits, the interpreter helper through FP_MODE after FXRSTOR,
//! XRSTOR or an x87 slow path, the resume stub's rebuild after the hooked MXCSR setter, the run
//! loop after a context restore), the run loop interprets while `fpx::interp_now_on` says so, and
//! the thread is back in generated code once every class is masked again.
//!
//! The hardware path (D4 M7): where the host keeps FPCR's trap enables for the unmasked
//! classes, the run loop runs generated code under them (`jit::test_hw_enables` stands in
//! for them under qemu, which has none and never traps), x87 zones switch FPCR for them, and
//! `hardware_traps_deliver_xm` checks the real traps on such a host (skipped elsewhere with a
//! SKIPPED line, and failing on Apple Silicon macOS, whose cores all keep them).
//!
//! The faults are checked against the interpreter (itself checked against a CPU's values in
//! tests/fp_exceptions.rs) and against three of those measured cases. The code tests pin the
//! generated code: with the switch off it is what it was before D4, and with the switch on and
//! everything masked it differs only by design (LDMXCSR +3 words, FLDCW +3 and an exit stub,
//! avx.rs `lanes()` +1 where a scalar float operation copied vvvv into the destination before
//! computing; packed MIN and MAX read vvvv in place, one word fewer; the flag record of a
//! producer whose flags only a float instruction reads, translate::fp_fault).
//!
//! ```text
//! export CARGO_TARGET_DIR=target/pregate-x86 \
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-Ctarget-cpu=apple-m1 -Ctarget-feature=-sb,-ssbs,-frintts'
//! cargo test -p vmmate-x86 --target aarch64-unknown-linux-gnu --test fp_mode --no-run
//! cd crates/vmmate-x86 && qemu-aarch64 -cpu neoverse-v1,sve=off -L /usr/aarch64-linux-gnu \
//!   ../../target/pregate-x86/aarch64-unknown-linux-gnu/debug/deps/fp_mode-<hash>
//! ```

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::fpx::{self, Switch};
use vmmate_x86::jit::{self, Config, SharedJit, fault};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

fn f(v: f32) -> u32 {
    v.to_bits()
}

fn ps(v: [u32; 4]) -> [u64; 2] {
    [
        v[0] as u64 | (v[1] as u64) << 32,
        v[2] as u64 | (v[3] as u64) << 32,
    ]
}

fn asm(body: &str) -> Vec<u8> {
    let src = format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .unwrap_or_else(|e| panic!("assemble: {e}\n{src}"))
        .func("p")
        .to_vec()
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

fn cfg(switch: Switch) -> Config {
    Config {
        fp_exceptions: switch,
        exact_de: true,
        ..Config::default()
    }
}

/// How a run ended and the state it ended in.
struct End {
    fault: Option<Fault>,
    cpu: CpuState,
}

/// Run `code` with `data` from `snap` (RDI = the data) in a fresh emulator.
fn run(code: &[u8], data: &[u8], snap: Snap, mode: Mode, switch: Switch) -> End {
    run_with(code, data, snap, mode, cfg(switch))
}

/// [`run`] with a whole Config.
fn run_with(code: &[u8], data: &[u8], snap: Snap, mode: Mode, c: Config) -> End {
    let case = Case {
        name: "fp_mode",
        code,
        data,
        snap,
        flag_mask: 0x8d5,
    };
    let r = testkit::run_emulated(&case, mode, c);
    End {
        fault: r.err(),
        cpu: testkit::last_state(),
    }
}

fn snap() -> Snap {
    let mut s = Snap {
        gpr: [0; 16],
        rflags: 0x202,
        mxcsr: 0x1f80,
        xmm: [[0; 2]; 16],
    };
    s.gpr[7] = testkit::window().data;
    s
}

/// What differs between the interpreter's end `a` and the JIT's `b` (empty: nothing); RFLAGS
/// only with `flags`, MXCSR only with `mxcsr`.
fn differs(a: &End, b: &End, flags: bool, mxcsr: bool) -> String {
    let mut s = String::new();
    if a.fault != b.fault {
        s += &format!(" fault {:?}/{:?}", a.fault, b.fault);
    }
    if a.cpu.rip != b.cpu.rip {
        s += &format!(" rip {:#x}/{:#x}", a.cpu.rip, b.cpu.rip);
    }
    if a.cpu.gpr != b.cpu.gpr {
        s += &format!(" gpr {:x?}/{:x?}", a.cpu.gpr, b.cpu.gpr);
    }
    if flags && a.cpu.rflags() & 0x8d5 != b.cpu.rflags() & 0x8d5 {
        s += &format!(" rflags {:#x}/{:#x}", a.cpu.rflags(), b.cpu.rflags());
    }
    if mxcsr && a.cpu.mxcsr != b.cpu.mxcsr {
        s += &format!(" mxcsr {:#x}/{:#x}", a.cpu.mxcsr, b.cpu.mxcsr);
    }
    if a.cpu.xmm != b.cpu.xmm {
        s += &format!(" xmm {:x?}/{:x?}", a.cpu.xmm, b.cpu.xmm);
    }
    if a.cpu.x87_cw_sw != b.cpu.x87_cw_sw {
        s += &format!(" cw_sw {:#x}/{:#x}", a.cpu.x87_cw_sw, b.cpu.x87_cw_sw);
    }
    s
}

/// A measured case of tests/fp_exceptions.rs (hw-xm on an AMD EPYC): the instruction, XMM0 and
/// XMM1, the MXCSR that unmasks its class and MXCSR in the context of the #XM it raised.
struct Measured {
    insn: &'static str,
    x0: [u64; 2],
    x1: [u64; 2],
    mx: u32,
    mx_out: u32,
}

/// 3e38f, hw-xm.c's `big`.
const BIG: u32 = 0x7f61_b1e6;

fn measured() -> [Measured; 3] {
    let one = |a: u32, b: u32| {
        (
            ps([a, f(7.0), f(7.0), f(7.0)]),
            ps([b, f(1.0), f(1.0), f(1.0)]),
        )
    };
    let (d0, d1) = one(f(1.0), 0);
    let (m0, m1) = one(BIG, BIG);
    let (s0, s1) = one(f(5.0), f(-1.0));
    [
        Measured {
            insn: "divss %xmm1,%xmm0",
            x0: d0,
            x1: d1,
            mx: 0x1d80,
            mx_out: 0x1d84,
        },
        Measured {
            insn: "mulss %xmm1,%xmm0",
            x0: m0,
            x1: m1,
            mx: 0x1b80,
            mx_out: 0x1ba8,
        },
        Measured {
            insn: "sqrtss %xmm1,%xmm0",
            x0: s0,
            x1: s1,
            mx: 0x1f00,
            mx_out: 0x1f01,
        },
    ]
}

/// The ways guest code changes MXCSR's masks while generated code runs.
#[derive(Clone, Copy, Debug)]
enum Restore {
    Ldmxcsr,
    Fxrstor,
    Xrstor,
}

/// Three images of `r`'s operand, 0x400 bytes apart: MXCSR 0x1f80 twice, then `mx`.
fn images(r: Restore, mx: u32) -> Vec<u8> {
    let mut d = vec![0u8; 0xc20];
    for (k, m) in [0x1f80, 0x1f80, mx].into_iter().enumerate() {
        let at = 0x400 * k;
        match r {
            Restore::Ldmxcsr => d[at..at + 4].copy_from_slice(&m.to_le_bytes()),
            Restore::Fxrstor | Restore::Xrstor => {
                d[at..at + 2].copy_from_slice(&0x37fu16.to_le_bytes());
                d[at + 24..at + 28].copy_from_slice(&m.to_le_bytes());
                d[at + 28..at + 32].copy_from_slice(&0xffffu32.to_le_bytes());
                if let Restore::Xrstor = r {
                    d[at + 512..at + 520].copy_from_slice(&3u64.to_le_bytes());
                }
            }
        }
    }
    d
}

/// Three iterations of: restore MXCSR by `r` from the next image, reload XMM0 and XMM1 from
/// 0xc00 and 0xc10, run `insn`. With `cross` the instruction starts a block of its own; else
/// one block holds the loop. Only the third image unmasks, so the fault comes in a linked loop.
fn restore_loop(r: Restore, insn: &str, cross: bool) -> String {
    let load = match r {
        Restore::Ldmxcsr => "ldmxcsr (%rsi)",
        Restore::Fxrstor => "fxrstor (%rsi)",
        Restore::Xrstor => "mov $3,%eax; xor %edx,%edx; xrstor (%rsi)",
    };
    let split = if cross {
        "cmp $3,%r8; jb 1f; ud2; "
    } else {
        ""
    };
    format!(
        "xor %r8d,%r8d; 2: mov %r8,%rsi; shl $10,%rsi; add %rdi,%rsi; {load}; {split}\
         1: movups 0xc00(%rdi),%xmm0; movups 0xc10(%rdi),%xmm1; {insn}; inc %r8; cmp $3,%r8; \
         jne 2b; nop"
    )
}

/// The offset of `insn` (its last occurrence) in the code of `body`.
fn offset_of(body: &str, insn: &str) -> u64 {
    let at = body.rfind(insn).expect("instruction in the body");
    asm(&body[..at]).len() as u64
}

fn le(v: [u64; 2]) -> Vec<u8> {
    [v[0].to_le_bytes(), v[1].to_le_bytes()].concat()
}

/// MXCSR's masks changed by LDMXCSR, FXRSTOR or XRSTOR in the same block as a faulting SSE
/// instruction and in the block before it: #XM at that instruction, with the state the
/// interpreter leaves and the CPU's MXCSR, XMM0 unchanged. Before the fix the JIT ran on to
/// the end: generated code did not leave when the masks changed.
///
/// RFLAGS is left out of the comparison: the loop's flags at the fault are dead in generated
/// code (`inc` and `cmp` overwrite them before any reader), and flag liveness (translate.rs)
/// does not count a fault as a reader, so the context shows the previous iteration's `cmp`
/// where the interpreter shows the `add`'s, as in every fault context the JIT reports.
#[test]
fn mask_changes_reach_the_next_instruction() {
    let _g = setup();
    let mut bad = Vec::new();
    for r in [Restore::Ldmxcsr, Restore::Fxrstor, Restore::Xrstor] {
        for m in measured() {
            for cross in [false, true] {
                let body = restore_loop(r, m.insn, cross);
                let code = asm(&body);
                let mut data = images(r, m.mx);
                data[0xc00..0xc10].copy_from_slice(&le(m.x0));
                data[0xc10..0xc20].copy_from_slice(&le(m.x1));
                let i = run(&code, &data, snap(), Mode::Interp, Switch::Interp);
                let j = run(&code, &data, snap(), Mode::Jit, Switch::Interp);
                let at = testkit::window().code + offset_of(&body, m.insn);
                let d = differs(&i, &j, false, true);
                let want = (Some(Fault::SimdFp), at, 2, m.x0, m.mx_out);
                let got = (j.fault, j.cpu.rip, j.cpu.gpr[8], j.cpu.xmm[0], j.cpu.mxcsr);
                if !d.is_empty() || got != want {
                    bad.push(format!(
                        "{r:?} {} cross {cross}: JIT {got:x?}, want {want:x?}; interpreter/JIT:{d}",
                        m.insn
                    ));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A context restore (a guest handler that sets MXCSR in the context and continues): the
/// next SSE instruction runs in the interpreter and raises #XM there.
#[test]
fn a_context_restore_unmasks() {
    let _g = setup();
    let mut bad = Vec::new();
    for m in measured() {
        let body = format!("ud2; {}; nop", m.insn);
        let code = asm(&body);
        let mut s = snap();
        s.xmm[0] = m.x0;
        s.xmm[1] = m.x1;
        let case = Case {
            name: m.insn,
            code: &code,
            data: &[0u8; 16],
            snap: s,
            flag_mask: 0x8d5,
        };
        let mut emu = Emulator::with_config(Mode::Jit, cfg(Switch::Interp));
        let r = testkit::run_emulated_on_resuming(
            &mut emu,
            true,
            &case,
            Mode::Jit,
            cfg(Switch::Interp),
            |c, f| {
                if f != Fault::InvalidOpcode {
                    return false;
                }
                c.mxcsr = m.mx;
                c.rip += 2;
                true
            },
        );
        let c = testkit::last_state();
        let want = (
            Some(Fault::SimdFp),
            testkit::window().code + 2,
            m.x0,
            m.mx_out,
        );
        let got = (r.err(), c.rip, c.xmm[0], c.mxcsr);
        if got != want {
            bad.push(format!("{}: {got:x?}, want {want:x?}", m.insn));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Unmasked, then masked again: the instructions in between run in the interpreter, and from
/// the masking LDMXCSR on the loop runs in generated code (the run loop's interpreted steps,
/// `jit::DAZ_STEPS`, count only those). Before the fix nothing was interpreted.
#[test]
fn masked_again_returns_to_generated_code() {
    let _g = setup();
    let body = "movl $0x1d80,(%rdi); movl $0x1f80,4(%rdi); ldmxcsr (%rdi); addss %xmm2,%xmm2; \
                addss %xmm2,%xmm2; ldmxcsr 4(%rdi); mov $1000,%ecx; 1: addss %xmm3,%xmm3; \
                dec %ecx; jnz 1b; nop";
    let code = asm(body);
    let mut s = snap();
    s.xmm[2] = ps([f(1.0); 4]);
    s.xmm[3] = ps([f(1.0); 4]);
    let i = run(&code, &[0u8; 16], s, Mode::Interp, Switch::Interp);
    let before = jit::DAZ_STEPS.load(Relaxed);
    let j = run(&code, &[0u8; 16], s, Mode::Jit, Switch::Interp);
    let steps = jit::DAZ_STEPS.load(Relaxed) - before;
    assert_eq!(differs(&i, &j, true, true), "");
    assert_eq!(j.fault, None);
    // addss, addss, and the LDMXCSR that masks again (the unmasking one is the FP_STEP's)
    assert_eq!(steps, 3, "instructions the run loop interpreted");
}

/// x87 status flags: FLDCW that unmasks a flag already set leaves generated code (the next
/// waiting instruction must deliver #MF, which only the interpreter does); FNCLEX or FNINIT
/// in the interpreter clears it and the loop after runs in generated code. A slow x87
/// instruction in the helper that sets an unmasked flag leaves through FP_MODE. Before the
/// fix generated code ran on in every case. No waiting instruction runs while the flag is
/// pending, so the test does not depend on #MF delivery (D4 M3). MXCSR is left out of the
/// comparison: the x87 division by zero in generated code sets MXCSR.ZE (the zone's host DZC
/// reaches it), with the switch off as well, where the interpreter leaves MXCSR alone.
#[test]
fn x87_changes_the_mode() {
    let _g = setup();
    let mut bad = Vec::new();
    for (body, steps, fp_mode) in [
        // the flag first (masked: in generated code), then FLDCW
        (
            "movw $0x37b,(%rdi); fldz; fld1; fdiv %st(1),%st; fldcw (%rdi); inc %eax; inc %eax; \
             fnclex; mov $500,%ecx; 1: inc %eax; dec %ecx; jnz 1b; nop",
            3,
            0,
        ),
        (
            "movw $0x37b,(%rdi); fldz; fld1; fdiv %st(1),%st; fldcw (%rdi); inc %eax; inc %eax; \
             fninit; mov $500,%ecx; 1: inc %eax; dec %ecx; jnz 1b; nop",
            3,
            0,
        ),
        // FLDCW first (no flag set: nothing pending, generated code goes on), then the
        // division takes the helper, which sets the unmasked flag
        (
            "movw $0x37b,(%rdi); fldcw (%rdi); fldz; fld1; fdiv %st(1),%st; inc %eax; inc %eax; \
             fnclex; mov $500,%ecx; 1: inc %eax; dec %ecx; jnz 1b; nop",
            3,
            1,
        ),
        // an unmasked control word alone changes nothing
        (
            "movw $0x37b,(%rdi); fldcw (%rdi); fld1; fld1; fadd %st(1),%st; mov $500,%ecx; \
             1: inc %eax; dec %ecx; jnz 1b; nop",
            0,
            0,
        ),
    ] {
        let code = asm(body);
        let i = run(&code, &[0u8; 16], snap(), Mode::Interp, Switch::Interp);
        let (s0, m0) = (
            jit::DAZ_STEPS.load(Relaxed),
            jit::FP_MODE_EXITS.load(Relaxed),
        );
        let j = run(&code, &[0u8; 16], snap(), Mode::Jit, Switch::Interp);
        let got = (
            jit::DAZ_STEPS.load(Relaxed) - s0,
            jit::FP_MODE_EXITS.load(Relaxed) - m0,
        );
        let d = differs(&i, &j, true, false);
        if got != (steps, fp_mode) || !d.is_empty() || j.fault.is_some() {
            bad.push(format!(
                "{body}: interpreted {} and FP_MODE exits {}, want {steps} and {fp_mode}; {:?}{d}",
                got.0, got.1, j.fault
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// The hooked MXCSR setter (pe/xtajit64.c, what an ARM64EC CRT's _controlfp reaches), entered
// inline through an entry thunk as in tests/native_fpcr.rs: x28 is the state, MXCSR = x0's
// low 16 bits, the FPCR word stale (state::FPCR_GIVEN_STALE); the thunk returns through
// `CpuState::resume`.
// On macOS the block is one atom (a symbol at its start, the callees .alt_entry): with
// subsections_via_symbols each global symbol starts an atom, and the linker placed the thunk
// and the offset word away from the callee, which then had no entry thunk (0 before it), so
// ec_call handed it to the dispatcher, which ran the native code as x86 (a page fault).
macro_rules! setter_code {
    ($p:literal, $alt:literal, $alt_div:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!($p, "vmm_fpmode_block:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_fpmode_setter) + 1"),
            concat!(".globl ", $p, "vmm_fpmode_setter"),
            $alt,
            concat!($p, "vmm_fpmode_setter:"),
            "and w9, w0, #0xffff",
            "str w9, [x28, #{mxcsr}]",
            "mov w9, #-1",
            "str w9, [x28, #{stale}]",
            "ret",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_fpmode_div0) + 1"),
            concat!(".globl ", $p, "vmm_fpmode_div0"),
            $alt_div,
            concat!($p, "vmm_fpmode_div0:"),
            "fmov d16, #1.0",
            "movi d17, #0",
            "fdiv d16, d16, d17",
            "ret",
            resume = const std::mem::offset_of!(CpuState, resume),
            mxcsr = const std::mem::offset_of!(CpuState, mxcsr),
            stale = const std::mem::offset_of!(CpuState, pending) + vmmate_x86::state::PENDING_FPCR,
        );
    };
}
#[cfg(target_os = "macos")]
setter_code!(
    "_",
    ".alt_entry _vmm_fpmode_setter",
    ".alt_entry _vmm_fpmode_div0"
);
#[cfg(not(target_os = "macos"))]
setter_code!("", "", "");

unsafe extern "C" {
    fn vmm_fpmode_setter();
    fn vmm_fpmode_div0();
}

/// A native ARM64EC callee that divides 1.0 by 0.0 in v16 (a zero-divide of its own, outside the
/// registers that hold the guest's XMM), called inline
/// 64 times from x64 code that unmasked zero-divide, on a host that keeps the trap enables
/// (fpx::Mode::Hw): `ec_call` drops the enables before native code (review of D4, M2), so the
/// callee takes no trap (fault.rs FP_TRAPS_HOST stays), and the resume stub arms them again:
/// the guest's DIVSS by zero after the loop raises #XM through the hardware trap. Before the
/// fix each call trapped in native code (64 host traps).
#[test]
fn native_callees_run_without_the_enables() {
    let _g = setup();
    if jit::hw_enables() & HW != HW {
        eprintln!("SKIPPED: no trap enables: native_callees_run_without_the_enables");
        return;
    }
    let fp = vmm_fpmode_div0 as *const () as u64;
    let body = format!(
        "ldmxcsr (%rdi); mov $64,%r12d; 0: movabs ${fp:#x},%rax; call *%rax; dec %r12d; \
         jnz 0b; divss %xmm1,%xmm0; nop"
    );
    let code = asm(&body);
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        (w.data as *mut u32).write(0x1d80);
    }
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
    unsafe { *(map as *mut u8).add((fp >> 15) as usize) |= 1 << ((fp >> 12) & 7) };
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            inline_ec: true,
            ..cfg(Switch::On)
        },
    );
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    emu.set_ec_bitmap(map as u64);
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.gpr[7] = w.data;
    cpu.xmm[0] = ps([f(1.0); 4]);
    let (host0, generated0) = (
        fault::FP_TRAPS_HOST.load(Relaxed),
        fault::FP_TRAPS.load(Relaxed),
    );
    // SAFETY: code, data and stack live in the window; the callee is this binary's.
    let exit = unsafe { emu.run(&mut cpu) };
    let (host, generated) = (
        fault::FP_TRAPS_HOST.load(Relaxed) - host0,
        fault::FP_TRAPS.load(Relaxed) - generated0,
    );
    drop(emu);
    // SAFETY: the mapping made above, which the emulator no longer reads.
    unsafe { libc::munmap(map, len) };
    assert_eq!(
        (exit, cpu.rip, cpu.gpr[12], host, generated),
        (
            Exit::Fault(Fault::SimdFp),
            w.code + offset_of(&body, "divss"),
            0,
            0,
            1
        ),
        "exit, rip, R12, traps in native code, traps in generated code"
    );
}

/// The hooked setter unmasks (`Config::native_fpcr`, whose resume stub rebuilds FPCR from
/// MXCSR), on the second pass of a loop, when the return goes straight back into generated
/// code: generated code is left at the return address, and the SSE instruction after the
/// call raises #XM in the interpreter. Before the fix the rebuild went back into generated
/// code, which ran on.
#[test]
fn the_hooked_setter_unmasks() {
    hooked_setter_unmasks(true);
}

/// As [`the_hooked_setter_unmasks`] with `Config::native_fpcr` off, its default: the switch
/// alone builds the resume stub's compare and rebuild. Before the fix
/// only native_fpcr built them, generated code ran on after the return, and DIVSS by zero,
/// MULSS overflow and SQRTSS(-1) gave Inf, Inf and NaN without #XM.
#[test]
fn the_hooked_setter_unmasks_without_native_fpcr() {
    hooked_setter_unmasks(false);
}

fn hooked_setter_unmasks(native_fpcr: bool) {
    let _g = setup();
    let fp = vmm_fpmode_setter as *const () as u64;
    let mut bad = Vec::new();
    for m in measured() {
        let body = format!(
            "mov $2,%r12d; mov $0x1f80,%ecx; 0: movabs ${fp:#x},%rax; call *%rax; \
             movups (%rdi),%xmm0; movups 16(%rdi),%xmm1; {}; mov ${:#x},%ecx; dec %r12d; \
             jnz 0b; nop",
            m.insn, m.mx
        );
        let code = asm(&body);
        let w = testkit::window();
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        // the EC code map (bit (a >> 12) & 7 of byte a >> 15): the setter's page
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
        unsafe { *(map as *mut u8).add((fp >> 15) as usize) |= 1 << ((fp >> 12) & 7) };
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                inline_ec: true,
                native_fpcr,
                ..cfg(Switch::Interp)
            },
        );
        let end = w.code + code.len() as u64;
        emu.add_exit(end);
        emu.set_ec_bitmap(map as u64);
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = w.code;
        cpu.gpr[4] = w.data + 0x8000;
        cpu.gpr[7] = w.data;
        // SAFETY: the window's data region is ours while the testkit lock is held.
        unsafe {
            let d = w.data as *mut u64;
            for (k, v) in [m.x0[0], m.x0[1], m.x1[0], m.x1[1]].into_iter().enumerate() {
                d.add(k).write(v);
            }
        }
        // SAFETY: code, data and stack live in the window; the setter is this binary's.
        let exit = unsafe { emu.run(&mut cpu) };
        drop(emu);
        // SAFETY: the mapping made above, which the emulator no longer reads.
        unsafe { libc::munmap(map, len) };
        let want = (
            Exit::Fault(Fault::SimdFp),
            w.code + offset_of(&body, m.insn),
            1,
            m.x0,
            m.mx_out,
        );
        let got = (exit, cpu.rip, cpu.gpr[12], cpu.xmm[0], cpu.mxcsr);
        if got != want {
            bad.push(format!("{}: {got:x?}, want {want:x?}", m.insn));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// ---- the generated code ----

/// The corpus for the code tests: (instruction, the words `Config::fp_exceptions` adds to it
/// with every exception masked: LDMXCSR 3, branching to its DAZ exit; FLDCW 3 and the 5 of
/// its own FP_STEP exit stub at the block's end; avx.rs `lanes()` 1 where a float operation
/// copied vvvv into the destination, VADDSS here, while VPADDD raises no exception and copies
/// it as before, and VADDPS and the 256-bit forms take other paths, packed VMIN/VMAX read vvvv in
/// place (1 less, 2 where the destination is the second source), scalar VMINSS and VCMPPS
/// compute lane 0 first (1 more); FWAIT, FSTSW and FSTCW 19: the pending-#MF test (6) and its
/// out-of-line helper call; no flag record: a flag
/// producer whose flags only a float instruction after it reads keeps one only under
/// Config::fault_flags, translate::fp_fault). Run from RDI = the data (an MXCSR word at 0, a control word
/// at 8, 2.0 at 16, FXSAVE and XSAVE areas at 0x400 and 0x800).
const CORPUS: &[(&str, i32)] = &[
    ("fninit", 0),
    ("mov $3,%eax", 0),
    ("xor %edx,%edx", 0),
    ("ldmxcsr (%rdi)", 3),
    ("stmxcsr 4(%rdi)", 0),
    ("vldmxcsr (%rdi)", 3),
    ("fldcw 8(%rdi)", 8),
    ("fnstcw 10(%rdi)", 0),
    ("fld1", 0),
    ("fldl 16(%rdi)", 0),
    ("fadd %st(1),%st", 0),
    ("fmul %st(1),%st", 0),
    ("fdivl 16(%rdi)", 0),
    ("fsqrt", 0),
    ("fstpl 24(%rdi)", 0),
    ("fstp %st(0)", 0),
    ("fnstsw %ax", 0),
    ("mov $3,%eax", 0),
    ("addss %xmm1,%xmm0", 0),
    ("divps %xmm2,%xmm3", 0),
    ("sqrtsd %xmm4,%xmm5", 0),
    ("cvtsi2ss %eax,%xmm6", 0),
    ("mulpd %xmm1,%xmm7", 0),
    ("minps %xmm1,%xmm2", 0),
    ("cvttps2dq %xmm1,%xmm2", 0),
    ("vaddps %xmm1,%xmm2,%xmm3", 0),
    ("vmulps %ymm4,%ymm5,%ymm6", 0),
    ("vdivpd %ymm1,%ymm2,%ymm3", 0),
    ("vaddss %xmm1,%xmm2,%xmm3", 1),
    ("vpaddd %xmm1,%xmm2,%xmm3", 0),
    ("vaddps (%rdi),%xmm2,%xmm3", 0),
    ("vaddps %xmm3,%xmm2,%xmm3", 0),
    ("vaddps %xmm1,%xmm3,%xmm3", 0),
    ("vsqrtps %xmm1,%xmm4", 0),
    ("fxsave 0x400(%rdi)", 0),
    ("fxrstor 0x400(%rdi)", 0),
    ("mov $3,%eax", 0),
    ("xsave 0x800(%rdi)", 0),
    ("xrstor 0x800(%rdi)", 0),
    ("add %rax,%rbx", 0),
    ("imul %rbx,%rcx", 0),
    ("fld1", 0),
    ("filds 8(%rdi)", 0),
    ("fdivp %st,%st(1)", 0),
    ("fistpl 32(%rdi)", 0),
    ("nop", 0),
];

/// More forms for [`switch_on_masked_differs_only_by_design`], placed before
/// [`CORPUS`]'s last NOP; [`switch_off_code_is_pinned`]'s hash covers [`CORPUS`] alone, as
/// taken before D4.
const CORPUS_MORE: &[(&str, i32)] = &[
    ("fwait", 19),
    ("fstsw %ax", 19),
    ("fstcw 12(%rdi)", 19),
    ("fnclex", 0),
    ("emms", 0),
    ("comiss %xmm1,%xmm0", 0),
    ("ucomisd %xmm1,%xmm0", 0),
    ("cmpltss %xmm1,%xmm0", 0),
    ("haddps %xmm1,%xmm2", 0),
    ("cvtps2pi %xmm1,%mm0", 0),
    ("vminps %xmm1,%xmm2,%xmm3", -1),
    ("vmaxps %ymm1,%ymm2,%ymm3", -1),
    ("vminps %xmm1,%xmm3,%xmm3", 0),
    ("vmaxpd %xmm1,%xmm2,%xmm1", -2),
    ("vminss %xmm1,%xmm2,%xmm3", 1),
    ("vcmpltps %xmm1,%xmm2,%xmm3", 1),
    ("vcvtps2pd %xmm1,%ymm2", 0),
    ("vcvtdq2ps %xmm1,%xmm2", 0),
    ("vfmadd231ps %xmm1,%xmm2,%xmm3", 0),
];

/// [`CORPUS`], with `more` [`CORPUS_MORE`] before its last NOP.
fn corpus_forms(more: bool) -> Vec<(&'static str, i32)> {
    let (last, head) = CORPUS.split_last().unwrap();
    let mut v = head.to_vec();
    if more {
        v.extend_from_slice(CORPUS_MORE);
    }
    v.push(*last);
    v
}

/// The corpus's code, and each instruction's offset in it with the words it gains.
fn corpus(more: bool) -> (Vec<u8>, Vec<(u64, i32)>) {
    let mut code = Vec::new();
    let mut at = Vec::new();
    for (insn, extra) in corpus_forms(more) {
        at.push((code.len() as u64, extra));
        code.extend(asm(insn));
    }
    (code, at)
}

/// The blocks the corpus leaves in a JIT with `switch`, everything masked: (guest entry, guest
/// end, host words), the guest addresses as offsets from the window's code.
fn corpus_blocks(switch: Switch, more: bool) -> Vec<(u64, u64, Vec<u32>)> {
    let (code, _) = corpus(more);
    let mut data = vec![0u8; 0xc00];
    data[0..4].copy_from_slice(&0x1f80u32.to_le_bytes());
    data[8..10].copy_from_slice(&0x37fu16.to_le_bytes());
    data[16..24].copy_from_slice(&2.0f64.to_bits().to_le_bytes());
    let case = Case {
        name: "corpus",
        code: &code,
        data: &data,
        snap: snap(),
        flag_mask: 0x8d5,
    };
    let shared = SharedJit::new(cfg(switch));
    let mut emu = Emulator::with_shared(shared.clone());
    let r = testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg(switch), |_| {});
    assert!(r.is_ok(), "corpus with {switch:?}: {r:?}");
    drop(emu);
    let base = testkit::window().code;
    let g = shared.lock();
    jit::test_block_code(&g)
        .into_iter()
        .map(|(rip, end, w)| (rip - base, end - base, w))
        .collect()
}

/// A word with its host-dependent fields cleared: the immediates of MOVZ/MOVN/MOVK (helper and
/// arena addresses), B/BL (stubs and links) and ADR/ADRP; with `rel`, also the offsets of
/// the in-block branches (B.cond, CBZ/CBNZ, TBZ/TBNZ, LDR literal), which words inserted
/// before their targets move.
fn norm(w: u32, rel: bool) -> u32 {
    if w & 0x1f80_0000 == 0x1280_0000 {
        w & !(0xffff << 5)
    } else if w & 0x7c00_0000 == 0x1400_0000 {
        w & 0xfc00_0000
    } else if w & 0x1f00_0000 == 0x1000_0000 {
        w & 0x9f00_001f
    } else if rel
        && (w & 0xff00_0010 == 0x5400_0000
            || w & 0x7e00_0000 == 0x3400_0000
            || w & 0x3b00_0000 == 0x1800_0000)
    {
        w & 0xff00_001f
    } else if rel && w & 0x7e00_0000 == 0x3600_0000 {
        w & 0xfff8_001f
    } else {
        w
    }
}

/// With the switch on and every exception masked, each block holds the words it holds with
/// the switch off, the by-design additions inserted (LDMXCSR and FLDCW: a check and its branch
/// to the FP_STEP exit, [`CORPUS`]), or for avx.rs `lanes()` one more move (lane 0 into a temporary
/// first); nothing else differs, and the two switch values generate the same code. Run in one
/// process, so helper addresses are equal; arena and stub addresses are cleared ([`norm`]).
#[test]
fn switch_on_masked_differs_only_by_design() {
    let _g = setup();
    let _h = hw_enables(0);
    let (_, at) = corpus(true);
    let forms = corpus_forms(true);
    let off = corpus_blocks(Switch::Off, true);
    let on = corpus_blocks(Switch::Interp, true);
    let on1 = corpus_blocks(Switch::On, true);
    let entries = |b: &[(u64, u64, Vec<u32>)]| b.iter().map(|x| (x.0, x.1)).collect::<Vec<_>>();
    assert_eq!(entries(&on), entries(&off), "the blocks");
    assert_eq!(entries(&on1), entries(&off), "the blocks");
    let mut bad = Vec::new();
    for ((rip, end, a), (_, _, b)) in off.iter().zip(&on) {
        let mut want = 0;
        let mut lanes = false;
        for (k, &(o, extra)) in at.iter().enumerate() {
            if o >= *rip && o < *end {
                want += extra;
                lanes |= extra != 0
                    && forms[k].0.starts_with("v")
                    && !forms[k].0.starts_with("vldmxcsr");
            }
        }
        let na: Vec<u32> = a.iter().map(|&w| norm(w, true)).collect();
        let nb: Vec<u32> = b.iter().map(|&w| norm(w, true)).collect();
        if nb.len() as i64 != na.len() as i64 + want as i64 {
            bad.push(format!(
                "block +{rip:#x}..+{end:#x}: {} words off, {} on, want {want} more",
                na.len(),
                nb.len()
            ));
            continue;
        }
        if !lanes {
            let mut it = nb.iter();
            if !na.iter().all(|w| it.any(|v| v == w)) {
                bad.push(format!(
                    "block +{rip:#x}: the switch-off words are not kept in order"
                ));
            }
        }
    }
    for ((rip, _, a), (_, _, b)) in on.iter().zip(&on1) {
        if a.iter()
            .map(|&w| norm(w, true))
            .ne(b.iter().map(|&w| norm(w, true)))
        {
            bad.push(format!(
                "block +{rip:#x}: Switch::On and Switch::Interp differ"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// FNV-1a over the switch-off code of the corpus (guest offsets, host words with their
/// host-dependent fields cleared).
fn off_hash() -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for (rip, end, w) in corpus_blocks(Switch::Off, false) {
        for v in [rip, end]
            .into_iter()
            .chain(w.iter().map(|&x| norm(x, false) as u64))
        {
            for b in v.to_le_bytes() {
                h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    h
}

/// The switch-off code of the corpus as before D4 (34df4f30): the hash was taken there and
/// here from the same corpus (and the JIT dump of both compared word by word, D4 M4
/// hand-back). A change to this code with the switch off fails here: check that it is meant,
/// then put the new hash in. The words depend on the host's features, so the hash holds under
/// the pregate's qemu-aarch64 (neoverse-v1) only.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the code depends on the host's features: pinned under the pregate's qemu-aarch64"
)]
fn switch_off_code_is_pinned() {
    let _g = setup();
    let h = off_hash();
    assert_eq!(
        h, OFF_HASH,
        "the switch-off code of the corpus changed: hash {h:#x}"
    );
}

const OFF_HASH: u64 = 0x4d4b_76f9_5672_818e;

/// [`jit::test_hw_enables`] for one test: the host's value again when it ends.
struct HwEnables;

impl Drop for HwEnables {
    fn drop(&mut self) {
        jit::test_hw_enables(None);
    }
}

fn hw_enables(v: u32) -> HwEnables {
    jit::test_hw_enables(Some(v));
    HwEnables
}

/// With the switch off the run loop never asks for the host's trap enables, so no process
/// without the switch probes them. Before the fix every dispatch asked.
#[test]
fn switch_off_never_reads_the_enables() {
    let _g = setup();
    let code = asm("mov $1000,%ecx; 1: addss %xmm3,%xmm3; dec %ecx; jnz 1b; nop");
    let before = jit::test_hw_enables_reads();
    let j = run(&code, &[0u8; 16], snap(), Mode::Jit, Switch::Off);
    assert_eq!(j.fault, None);
    assert_eq!(jit::test_hw_enables_reads() - before, 0, "hw_enables reads");
}

/// The hardware path's trap enables (the M2 keeps all three).
const HW: u32 = fpx::FPCR_IOE | fpx::FPCR_DZE | fpx::FPCR_OFE;

/// The hardware path (D4 M7): with the switch on and zero-divide unmasked on a host that keeps
/// its trap enable, the thread is in fpx::Mode::Hw and the loop runs in generated code under
/// FPCR.DZE (nothing is interpreted but the unmasking LDMXCSR's FP_STEP re-run, which
/// jit::DAZ_STEPS does not count); without the enable the mode is Interp and every instruction
/// after the LDMXCSR is interpreted. The results are the interpreter's either way. Under qemu
/// the enables do not stick and nothing traps; the arming itself is checked in
/// jit::hw_stub_tests. Before the fix the hardware mode was interpreted too.
#[test]
fn hw_mode_runs_generated_code() {
    let _g = setup();
    let body = "movl $0x1d80,(%rdi); ldmxcsr (%rdi); mov $1000,%ecx; 1: addss %xmm3,%xmm3; \
                dec %ecx; jnz 1b; nop";
    let code = asm(body);
    let mut s = snap();
    s.xmm[3] = ps([f(1.0); 4]);
    let i = run(&code, &[0u8; 16], s, Mode::Interp, Switch::Interp);
    let mut steps = Vec::new();
    for v in [HW, fpx::FPCR_DZE, 0] {
        let _h = hw_enables(v);
        let before = jit::DAZ_STEPS.load(Relaxed);
        let j = run(&code, &[0u8; 16], s, Mode::Jit, Switch::On);
        steps.push(jit::DAZ_STEPS.load(Relaxed) - before);
        assert_eq!(differs(&i, &j, true, true), "", "enables {v:#x}");
        assert_eq!(j.fault, None);
    }
    assert_eq!(
        steps[..2],
        [0, 0],
        "interpreted steps under the enables: {steps:?}"
    );
    assert!(
        steps[2] >= 3000,
        "interpreted steps without them: {steps:?}"
    );
}

/// Translated x87 zones where the stubs arm the trap enables: each zone's entry and end test
/// MXCSR's masks too (an EOR before the AND, whose immediate widens), so that FPCR is switched
/// to the host default and no trap reaches x87 code; nothing else differs but the block's own
/// code offsets after them. Without the enables
/// the code is the switch-off-equal code of [`switch_on_masked_differs_only_by_design`].
#[test]
fn hw_arming_switches_x87_zones() {
    let _g = setup();
    let plain = {
        let _h = hw_enables(0);
        corpus_blocks(Switch::On, true)
    };
    let armed = {
        let _h = hw_enables(HW);
        corpus_blocks(Switch::On, true)
    };
    const EOR: u32 = 0x5219_1611; // eor w17, w16, #0x1f80
    const AND: (u32, u32) = (0x1213_0a11, 0x1219_2231); // and w17, w16, #0xe000 / w17, #0xff80
    let mut bad = Vec::new();
    let mut zones = 0;
    assert_eq!(plain.len(), armed.len(), "the blocks");
    for ((rip, _, a), (_, _, b)) in plain.iter().zip(&armed) {
        let na: Vec<u32> = a.iter().map(|&w| norm(w, true)).collect();
        let nb: Vec<u32> = b.iter().map(|&w| norm(w, true)).collect();
        let kept: Vec<u32> = nb.iter().copied().filter(|&w| w != EOR).collect();
        zones += nb.len() - kept.len();
        if kept.len() != na.len() {
            bad.push(format!(
                "block +{rip:#x}: {} words, {} armed",
                na.len(),
                nb.len()
            ));
            continue;
        }
        for (x, y) in na.iter().zip(&kept) {
            // (words below 0x10000 are not instructions but the block's offsets of its own
            // code, moved by the inserted words)
            let moved = *x < 0x1_0000 && *y < 0x1_0000 && y > x;
            if x != y && (*x, *y) != AND && !moved {
                bad.push(format!("block +{rip:#x}: {x:#010x} armed {y:#010x}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert!(zones >= 2, "x87 zone tests armed: {zones}");
}

/// The hardware trap itself (D4 M7; runs only on a host that keeps the enables, i.e. not
/// under qemu): an instruction of generated code raises an unmasked invalid, zero-divide or
/// overflow, FPCR traps it (fault.rs try_fp_trap, fault::FP_TRAPS), and the interpreter re-runs
/// it and delivers #XM there with the interpreter's state. Among the cases the forms whose
/// invalid comes from a quiet NaN: COMISS (FCMPE), MINSS and CMPLTSS (FCMGT).
#[test]
fn hardware_traps_deliver_xm() {
    let _g = setup();
    let apple = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    if !hw_traps_here(jit::hw_enables(), apple).unwrap_or_else(|e| panic!("{e}")) {
        return;
    }
    let qnan = 0x7fc0_0000;
    let mut cases: Vec<(&str, [u64; 2], [u64; 2], u32)> = measured()
        .iter()
        .map(|m| (m.insn, m.x0, m.x1, m.mx))
        .collect();
    let x0 = ps([f(1.0); 4]);
    let x1 = ps([qnan, f(1.0), f(1.0), f(1.0)]);
    cases.push(("comiss %xmm1,%xmm0", x0, x1, 0x1f00));
    cases.push(("minss %xmm1,%xmm0", x0, x1, 0x1f00));
    cases.push(("cmpltss %xmm1,%xmm0", x0, x1, 0x1f00));
    // VEX forms whose destination is neither source (avx.rs `lanes()`): XMM2 as before the
    // instruction in the #XM's state
    cases.push(("vminps %xmm1,%xmm0,%xmm2", x0, x1, 0x1f00));
    cases.push(("vmaxps %ymm1,%ymm0,%ymm2", x0, x1, 0x1f00));
    cases.push(("vdivss %xmm1,%xmm0,%xmm2", x0, ps([0, 0, 0, 0]), 0x1d80));
    let mut bad = Vec::new();
    for (insn, a, b, mx) in cases {
        let body = format!("ldmxcsr (%rdi); {insn}; nop");
        let code = asm(&body);
        let mut data = vec![0u8; 16];
        data[0..4].copy_from_slice(&mx.to_le_bytes());
        let mut s = snap();
        s.xmm[0] = a;
        s.xmm[1] = b;
        s.xmm[2] = ps([f(7.0); 4]);
        let i = run(&code, &data, s, Mode::Interp, Switch::On);
        let t0 = fault::FP_TRAPS.load(Relaxed);
        let j = run(&code, &data, s, Mode::Jit, Switch::On);
        let traps = fault::FP_TRAPS.load(Relaxed) - t0;
        let d = differs(&i, &j, false, true);
        if !d.is_empty() || j.fault != Some(Fault::SimdFp) || traps == 0 {
            bad.push(format!(
                "{insn}: {:?}, traps {traps}; interpreter/JIT:{d}",
                j.fault
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Whether a host keeping the trap enables `host` runs [`hardware_traps_deliver_xm`].
/// On Apple Silicon macOS (`apple`) a missing enable fails: every Apple core
/// keeps all three (the M2 probe), so a missing one
/// means fpx::host_enables is broken: the error says which. Elsewhere (qemu has none) the test
/// is skipped with a line on stderr that libtest does not capture, naming the missing classes.
fn hw_traps_here(host: u32, apple: bool) -> Result<bool, String> {
    let missing: Vec<&str> = [
        (fpx::FPCR_IOE, "invalid (IOE)"),
        (fpx::FPCR_DZE, "zero-divide (DZE)"),
        (fpx::FPCR_OFE, "overflow (OFE)"),
    ]
    .into_iter()
    .filter(|&(e, _)| host & e == 0)
    .map(|(_, n)| n)
    .collect();
    if missing.is_empty() {
        return Ok(true);
    }
    if apple {
        return Err(format!(
            "no trap enables for {} on Apple Silicon macOS, which keeps them all",
            missing.join(", ")
        ));
    }
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED: no trap enables ({}): hardware_traps_deliver_xm",
        missing.join(", ")
    );
    Ok(false)
}

/// [`hw_traps_here`] fails on Apple Silicon macOS without an enable, and skips elsewhere.
/// Before the fix the test returned silently on every host.
#[test]
fn a_missing_trap_enable_fails_on_apple_silicon() {
    assert_eq!(hw_traps_here(HW, true), Ok(true));
    assert_eq!(hw_traps_here(HW, false), Ok(true));
    for host in [0, HW & !fpx::FPCR_DZE] {
        assert_eq!(hw_traps_here(host, false), Ok(false));
        let r = hw_traps_here(host, true);
        assert!(r.is_err(), "host {host:#x} on Apple Silicon macOS: {r:?}");
    }
    assert_eq!(
        hw_traps_here(HW & !fpx::FPCR_DZE, true),
        Err(
            "no trap enables for zero-divide (DZE) on Apple Silicon macOS, which keeps them all"
                .into()
        )
    );
}

/// The forms whose invalid comes from a quiet NaN (COMISS, the signalling CMP predicates,
/// MIN/MAX) need no detour through the interpreter on the hardware path: their generated code
/// computes with Arm compares that trap on a quiet NaN under FPCR.IOE (FCMPE, FCMGT, FCMGE;
/// the M2 probe), as x86 raises
/// IE there; the quiet forms (UCOMISS, CMPEQ) use FCMP and FCMEQ, which trap only on a
/// signalling NaN, as x86 raises. This pins those choices: a change to FCMP, FCMEQ or FMIN
/// would lose the trap.
#[test]
fn quiet_nan_invalid_forms_use_trapping_compares() {
    let _g = setup();
    let code = asm(
        "comiss %xmm1,%xmm0; cmpltss %xmm1,%xmm0; minss %xmm1,%xmm0; \
                    maxss %xmm1,%xmm0; cmpltps %xmm1,%xmm0; cmpleps %xmm1,%xmm0; \
                    minps %xmm1,%xmm0; nop",
    );
    let case = Case {
        name: "compares",
        code: &code,
        data: &[0u8; 16],
        snap: snap(),
        flag_mask: 0x8d5,
    };
    let shared = SharedJit::new(cfg(Switch::On));
    let mut emu = Emulator::with_shared(shared.clone());
    let r = testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg(Switch::On), |_| {});
    assert!(r.is_ok(), "{r:?}");
    drop(emu);
    let g = shared.lock();
    let words: Vec<u32> = jit::test_block_code(&g)
        .into_iter()
        .flat_map(|b| b.2)
        .collect();
    let count = |mask: u32, op: u32| words.iter().filter(|&&w| w & mask == op).count();
    // FCMPE Sn, Sm; FCMGT Sd, Sn, Sm; FCMGT/FCMGE Vd.4S
    let fcmpe = count(0xffe0_fc1f, 0x1e20_2010);
    let fcmgt_s = count(0xffe0_fc00, 0x7ea0_e400);
    let fcmgx_v = count(0xffe0_fc00, 0x6ea0_e400) + count(0xffe0_fc00, 0x6e20_e400);
    assert_eq!(
        (fcmpe, fcmgt_s, fcmgx_v),
        (1, 3, 3),
        "FCMPE, FCMGT scalar, FCMGT/FCMGE 4S"
    );
}

/// The host words of the blocks `body` leaves in a JIT with `switch`, everything masked.
fn body_words(body: &str, switch: Switch) -> Vec<u32> {
    let code = asm(body);
    let case = Case {
        name: "lanes",
        code: &code,
        data: &[0u8; 16],
        snap: snap(),
        flag_mask: 0x8d5,
    };
    let shared = SharedJit::new(cfg(switch));
    let mut emu = Emulator::with_shared(shared.clone());
    let r = testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg(switch), |_| {});
    assert!(r.is_ok(), "{body} with {switch:?}: {r:?}");
    drop(emu);
    let g = shared.lock();
    jit::test_block_code(&g)
        .into_iter()
        .flat_map(|b| b.2)
        .collect()
}

/// A VEX lane operation whose destination is neither source (avx.rs `lanes()`): with the
/// switch on, no SIMD data-processing word writes the destination (XMM2 = V2) before the
/// operation's last trapping word (FCMGT for MIN and MAX, FDIV for VDIVSS), so a hardware trap
/// there finds XMM2 as before the instruction (`hardware_traps_deliver_xm` checks the trap
/// itself on a host that keeps the enables). Without the switch vvvv is copied into the
/// destination first, which the check sees. Packed MIN and MAX cost one word less than
/// without the switch (vvvv read in place), VDIVSS one more (lane 0 into a temporary). Before
/// the fix VMINPS and VMAXPS cost one more, as VDIVSS.
#[test]
fn lane_destination_changes_after_the_trapping_word() {
    let _g = setup();
    let _h = hw_enables(0);
    const FCMGT_V: (u32, u32) = (0xbfa0_fc00, 0x2ea0_e400);
    const FDIV_S: (u32, u32) = (0xff20_fc00, 0x1e20_1800);
    let mut bad = Vec::new();
    for (body, trap, extra) in [
        ("vminps %xmm1,%xmm0,%xmm2; nop", FCMGT_V, -1),
        ("vmaxps %ymm1,%ymm0,%ymm2; nop", FCMGT_V, -1),
        ("vminpd %xmm1,%xmm0,%xmm2; nop", FCMGT_V, -1),
        ("vdivss %xmm1,%xmm0,%xmm2; nop", FDIV_S, 1),
    ] {
        let early = |w: &[u32]| {
            let t = w.iter().rposition(|&x| x & trap.0 == trap.1);
            let d = w.iter().position(|&x| (x >> 25) & 7 == 7 && x & 0x1f == 2);
            match (t, d) {
                (Some(t), Some(d)) => Some(d < t),
                _ => None,
            }
        };
        let off = body_words(body, Switch::Off);
        for switch in [Switch::Interp, Switch::On] {
            let on = body_words(body, switch);
            if early(&on) != Some(false) {
                bad.push(format!(
                    "{body} with {switch:?}: destination written early: {:?}",
                    early(&on)
                ));
            }
            if on.len() as i64 != off.len() as i64 + extra {
                bad.push(format!(
                    "{body} with {switch:?}: {} words, {} off, want {extra:+}",
                    on.len(),
                    off.len()
                ));
            }
        }
        if early(&off) != Some(true) {
            bad.push(format!(
                "{body} off: the check does not see vvvv copied first"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// One run of `body` in the JIT with tier 2 on (`Config::tier2` 4; without exact_de, which
/// tier 2 refuses for float work): the regions installed and refused during it, the fault, and
/// the blocks left in the cache.
fn tier2_run(body: &str, mx: u32, switch: Switch) -> (u64, u64, Option<Fault>, Vec<Vec<u32>>) {
    let code = asm(body);
    let mut data = vec![0u8; 16];
    data[0..4].copy_from_slice(&mx.to_le_bytes());
    data[8..10].copy_from_slice(&0x37bu16.to_le_bytes());
    let mut s = snap();
    s.xmm[0] = ps([f(1.0); 4]);
    s.xmm[1] = ps([f(0.5); 4]);
    let cfg = Config {
        tier2: 4,
        exact_de: false,
        ..cfg(switch)
    };
    let case = Case {
        name: "tier2",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0x8d5,
    };
    let shared = SharedJit::new(cfg);
    let mut emu = Emulator::with_shared(shared.clone());
    let before = jit::tier2_stats();
    let r = testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg, |_| {});
    let after = jit::tier2_stats();
    drop(emu);
    let g = shared.lock();
    let words = jit::test_block_code(&g).into_iter().map(|b| b.2).collect();
    (
        after.regions - before.regions,
        after.refused - before.refused,
        r.err(),
        words,
    )
}

/// Tier 2 forms no region while a float exception class is unmasked: a hot ADDPS loop after
/// LDMXCSR with each of MXCSR's six classes unmasked in turn, with the switch off (generated
/// code, the region compiler refuses: lower.rs "MXCSR mode"), on with the hardware path's
/// enables (invalid, zero-divide and overflow: fpx::Mode::Hw, generated code, refused the same
/// way; the other three: Mode::Interp) and `interp` (Mode::Interp: everything interpreted);
/// and with an x87 exception pending under an unmasking control word (Mode::Interp). With
/// everything masked the same loop forms a region under each switch, and the region's entry
/// tests MXCSR's masks and controls (`and w16, w16, #0xffc0`, then the compare and B.NE out),
/// so a thread that unmasks a class later leaves it. An x87 control word that unmasks with
/// nothing pending is fpx::Mode::Masked and forms a region (no x87 instruction is in one).
/// Fails without lower.rs's MXCSR check (the off and hardware cases form regions) or without
/// the entry guard's mask compare.
#[test]
fn tier2_refuses_unmasked_classes() {
    let _g = setup();
    const LOOP: &str = "mov $3000,%ecx; 1: addps %xmm1,%xmm0; dec %ecx; jnz 1b; nop";
    const GUARD_AND: u32 = 0x121a_2610;
    const CMP_W16_W17: u32 = 0x6b11_021f;
    let sse = format!("ldmxcsr (%rdi); {LOOP}");
    let x87 = format!("fldz; fld1; fdiv %st(1),%st; fldcw 8(%rdi); {LOOP}");
    let x87_cw = format!("fldcw 8(%rdi); {LOOP}");
    let mut bad = Vec::new();
    let mut check = |what: String, body: &str, mx: u32, switch: Switch, hw: u32, want: bool| {
        let _h = hw_enables(hw);
        let (regions, refused, fault, words) = tier2_run(body, mx, switch);
        if fault.is_some() || (regions > 0) != want {
            bad.push(format!(
                "{what} {switch:?}: {regions} regions, {refused} refused, {fault:?}, want a region: {want}"
            ));
        }
        if want {
            let guarded = words.iter().any(|w| {
                w.windows(4)
                    .any(|x| x[0] == GUARD_AND && x[1..].contains(&CMP_W16_W17))
            });
            if !guarded {
                bad.push(format!(
                    "{what} {switch:?}: no MXCSR guard at a region's entry"
                ));
            }
        }
    };
    for switch in [Switch::Off, Switch::Interp, Switch::On] {
        check("masked".into(), &sse, 0x1f80, switch, HW, true);
        check(
            "x87 control word unmasked".into(),
            &x87_cw,
            0x1f80,
            switch,
            HW,
            true,
        );
    }
    for class in [fpx::IE, fpx::DE, fpx::ZE, fpx::OE, fpx::UE, fpx::PE] {
        let mx = 0x1f80 & !(class << 7);
        for switch in [Switch::Off, Switch::Interp, Switch::On] {
            check(format!("MXCSR {mx:#x}"), &sse, mx, switch, HW, false);
        }
    }
    check("x87 pending".into(), &x87, 0x1f80, Switch::On, HW, false);
    check("x87 pending".into(), &x87, 0x1f80, Switch::Interp, 0, false);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The flags in an #XM's context are the guest's with the switch on and Config::fault_flags
/// on: a flag producer whose flags the block overwrites after the divide (ADD writes all six,
/// so no later instruction reads them) still has them in the context. Through LDMXCSR's FP_STEP
/// exit (the interpreter runs the divide), on every host; through the hardware trap (the
/// unmasking LDMXCSR first, then generated code under FPCR.DZE) only where the host keeps the
/// enables. The values are an AMD EPYC's (the context's EFLAGS & 0x8d5 in the SIGFPE handler;
/// x86abi3 integ hw-xm-fl.c: `cmp $7` with EAX 5: 0x91, `add $0x7ffffff8` with EAX 9: 0x890).
/// Before 09622f45 (float instructions no flag readers) the FP_STEP case showed the flags from
/// before the CMP (0). Without fault_flags, the switch's default, see
/// [`xm_context_live_flags_are_the_guests`].
#[test]
fn xm_context_flags_are_the_guests() {
    xm_context_flags(
        "add $1,%ecx; nop",
        Config {
            fault_flags: true,
            ..cfg(Switch::On)
        },
    );
}

/// With the switch on and Config::fault_flags off (the defaults), the flags an #XM context
/// shows are exact where the program can read them: here LAHF and JO after the divide read all
/// six. A dead flag may show an older producer's value there (as at any fault without
/// fault_flags), so the masked code carries no flag record (translate::fp_fault).
#[test]
fn xm_context_live_flags_are_the_guests() {
    xm_context_flags("lahf; jo 1f; 1: nop", cfg(Switch::On));
}

/// The cases of [`xm_context_flags_are_the_guests`], `tail` after the divide, in the JIT with `c`
/// (its switch On and Interp).
fn xm_context_flags(tail: &str, c: Config) {
    let _g = setup();
    let host = jit::hw_enables();
    let mut cases = vec![(
        format!("mov $5,%eax; cmp $7,%eax; ldmxcsr (%rdi); divss %xmm1,%xmm0; {tail}"),
        0x91u64,
        0u32,
    )];
    if host & HW == HW {
        cases.push((
            format!("ldmxcsr (%rdi); mov $9,%eax; add $0x7ffffff8,%eax; divss %xmm1,%xmm0; {tail}"),
            0x890,
            HW,
        ));
    } else {
        eprintln!("xm_context_flags: hardware case skipped, enables {host:#x}");
    }
    let mut data = vec![0u8; 16];
    data[0..4].copy_from_slice(&0x1d80u32.to_le_bytes());
    let mut s = snap();
    s.xmm[0] = ps([f(1.0); 4]);
    let mut bad = Vec::new();
    for (body, want, hw) in cases {
        let code = asm(&body);
        let _h = hw_enables(hw);
        let i = run(&code, &data, s, Mode::Interp, Switch::On);
        for switch in [Switch::On, Switch::Interp] {
            let j = run_with(
                &code,
                &data,
                s,
                Mode::Jit,
                Config {
                    fp_exceptions: switch,
                    ..c
                },
            );
            let fl = j.cpu.rflags() & 0x8d5;
            let d = differs(&i, &j, true, true);
            if j.fault != Some(Fault::SimdFp) || fl != want || !d.is_empty() {
                bad.push(format!(
                    "{body} {switch:?}: {:?}, flags {fl:#x} want {want:#x};{d}",
                    j.fault
                ));
            }
        }
        if i.cpu.rflags() & 0x8d5 != want {
            bad.push(format!(
                "{body}: the interpreter's flags {:#x}",
                i.cpu.rflags()
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Masked cost of the switch on this host (ignored; run with --release --ignored --nocapture):
/// each kernel loops `FPX_BENCH_ITERS` times (default 2,000,000) in a warm emulator, every
/// exception masked, with the switch off and on, Config::native_fpcr off and on; the best of
/// `FPX_BENCH_TAKES` (default 9) alternating takes, in ns per iteration, and the generated
/// words of the kernel's blocks.
#[test]
#[ignore = "a timing run: cargo test --release --test fp_mode -- --ignored --nocapture masked_cost_bench"]
fn masked_cost_bench() {
    let _g = setup();
    let env = |k: &str, d: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let iters = env("FPX_BENCH_ITERS", 2_000_000);
    let takes = env("FPX_BENCH_TAKES", 9);
    const KERNELS: &[(&str, &str)] = &[
        (
            "int",
            "1: add %eax,%edx; lea 8(%rsi),%rsi; xor %r8d,%r8d; imul %edx,%r9d; dec %ecx; jnz 1b",
        ),
        (
            "sse",
            "1: movss 16(%rdi),%xmm0; mulss %xmm1,%xmm0; add $4,%rsi; addss %xmm0,%xmm2; \
             cmp %rax,%rbx; sqrtss %xmm2,%xmm3; and $0xff,%eax; divss %xmm4,%xmm5; dec %ecx; jnz 1b",
        ),
        (
            "ps",
            "1: movaps %xmm6,%xmm0; mulps %xmm1,%xmm0; addps %xmm0,%xmm2; lea 16(%rsi),%rsi; \
             add %eax,%edx; minps %xmm2,%xmm3; cvttps2dq %xmm3,%xmm4; vaddps %ymm1,%ymm2,%ymm7; \
             sub $1,%ecx; jnz 1b",
        ),
        (
            "x87",
            "1: fldl 16(%rdi); fmul %st(0),%st; faddl 16(%rdi); fsqrt; fstpl 24(%rdi); add %eax,%edx; \
             dec %ecx; jnz 1b",
        ),
        (
            "ftol",
            "1: fldl 16(%rdi); fnstcw 10(%rdi); fldcw 8(%rdi); fistpl 32(%rdi); fldcw 10(%rdi); \
             dec %ecx; jnz 1b",
        ),
        (
            "mxcsr",
            "1: stmxcsr 4(%rdi); ldmxcsr (%rdi); addss %xmm1,%xmm0; add %eax,%edx; dec %ecx; jnz 1b",
        ),
        (
            "x87sse",
            "1: fldl 16(%rdi); fmull 16(%rdi); fstpl 24(%rdi); addsd %xmm1,%xmm0; mulsd %xmm0,%xmm2; \
             add %eax,%edx; dec %ecx; jnz 1b",
        ),
    ];
    let mut data = vec![0u8; 64];
    data[0..4].copy_from_slice(&0x1f80u32.to_le_bytes());
    data[8..10].copy_from_slice(&0xf7fu16.to_le_bytes());
    data[16..24].copy_from_slice(&1.0000001f64.to_bits().to_le_bytes());
    let mut s = snap();
    s.xmm[1] = ps([f(1.0000001); 4]);
    s.xmm[4] = ps([f(3.0); 4]);
    s.xmm[5] = ps([f(1.0); 4]);
    s.xmm[6] = ps([f(1.5); 4]);
    let arms: [(&str, Switch, bool); 4] = [
        ("off", Switch::Off, false),
        ("on", Switch::On, false),
        ("off+nfpcr", Switch::Off, true),
        ("on+nfpcr", Switch::On, true),
    ];
    eprintln!(
        "masked_cost_bench: host enables {:#x}, {iters} iterations, best of {takes}",
        jit::hw_enables()
    );
    for (name, body) in KERNELS {
        let code = asm(&format!("mov ${iters},%ecx; {body}; nop"));
        let case = Case {
            name: "masked_cost_bench",
            code: &code,
            data: &data,
            snap: s,
            flag_mask: 0x8d5,
        };
        let mut emus: Vec<(Emulator, std::sync::Arc<SharedJit>, Config)> = arms
            .iter()
            .map(|&(_, sw, nf)| {
                let c = Config {
                    native_fpcr: nf,
                    inline_ec: true,
                    ..cfg(sw)
                };
                let shared = SharedJit::new(c);
                (Emulator::with_shared(shared.clone()), shared, c)
            })
            .collect();
        let mut best = vec![f64::MAX; arms.len()];
        let mut first: Option<Snap> = None;
        for take in 0..=takes {
            for (k, (emu, _, c)) in emus.iter_mut().enumerate() {
                let t = std::time::Instant::now();
                let r = testkit::run_emulated_on(
                    emu,
                    take == 0 && k == 0,
                    &case,
                    Mode::Jit,
                    *c,
                    |_| {},
                );
                let ns = t.elapsed().as_nanos() as f64 / iters as f64;
                let (snap_out, _) = r.unwrap_or_else(|e| panic!("{name} {}: {e:?}", arms[k].0));
                match &first {
                    None => first = Some(snap_out),
                    Some(f0) => {
                        assert_eq!(f0.xmm, snap_out.xmm, "{name} {}: results differ", arms[k].0)
                    }
                }
                if take > 0 {
                    best[k] = best[k].min(ns);
                }
            }
        }
        let words: Vec<usize> = emus
            .iter()
            .map(|(_, sh, _)| {
                jit::test_block_code(&sh.lock())
                    .iter()
                    .map(|b| b.2.len())
                    .sum()
            })
            .collect();
        let mut line = format!("{name:7}");
        for (k, (a, _, _)) in arms.iter().enumerate() {
            line += &format!(" {a} {:.3} ns/it ({} words)", best[k], words[k]);
        }
        line += &format!(
            " | on/off {:+.1}% on+nfpcr/off+nfpcr {:+.1}%",
            (best[1] / best[0] - 1.0) * 100.0,
            (best[3] / best[2] - 1.0) * 100.0
        );
        eprintln!("{line}");
        drop(emus);
    }
}
