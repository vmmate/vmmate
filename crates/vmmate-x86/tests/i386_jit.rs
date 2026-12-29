//! i386 code in generated code: 32-bit snippets run from a window in the low
//! 4 GiB, where WoW64 guests live, through the interpreter and the JIT (`Config::bits32`), and
//! must end in the same state. Linux maps the window with MAP_FIXED_NOREPLACE
//! (`testkit::window32`), natively on aarch64 or under qemu-aarch64; macOS maps it over
//! __PAGEZERO only in a test binary holding the cross-architecture entitlement (the entitled
//! runner) and skips otherwise (`testkit::skip_i386`). Its own test binary: the guest-fault
//! handlers are process-wide.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit::{self, Case, Rng, Snap};
use vmmate_x86::{Fault, Mode};

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;

fn code32(body: &str) -> Vec<u8> {
    let src = format!(".code32\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

/// A start state: random 32-bit registers, ESP, EBX, ESI and EDI into the data region.
fn snap32(rng: &mut Rng) -> Snap {
    let w = testkit::window32();
    let mut s = Snap::default();
    for r in &mut s.gpr {
        *r = rng.u64() & 0xffff_ffff;
    }
    s.gpr[4] = w.data + 0x8000;
    s.gpr[3] = w.data;
    s.gpr[6] = w.data + 0x400;
    s.gpr[7] = w.data + 0x800;
    s.rflags = 0x202;
    s.mxcsr = 0x1f80;
    for x in &mut s.xmm {
        *x = [rng.u64(), rng.u64()];
    }
    s
}

/// The data region: doubles at 0..0x100 (`doubles`), random bytes after.
fn data32(rng: &mut Rng, doubles: &[f64]) -> Vec<u8> {
    let mut d: Vec<u8> = (0..0x1000).map(|_| rng.u64() as u8).collect();
    for (k, v) in doubles.iter().enumerate() {
        d[8 * k..8 * k + 8].copy_from_slice(&v.to_le_bytes());
    }
    d
}

/// Run `body` in both executors from the same state; they must agree (registers under
/// `flags`, data, x87 state). The x87 fast paths are compared without exception delivery
/// (`Config::fp_exceptions` off: an unmasked exception only sets ES, as the x87 levers model it);
/// with it on (the default, audit D4) both executors must stop with the same fault at the same
/// instruction, or both run to the end alike.
fn same(name: &str, body: &str, flags: u64, doubles: &[f64], seeds: u64) {
    let off = Config {
        fp_exceptions: vmmate_x86::fpx::Switch::Off,
        ..Config::default()
    };
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code32(body);
    for seed in 1..=seeds {
        let mut rng = Rng(0x1386_0000 + seed);
        let snap = snap32(&mut rng);
        let data = data32(&mut rng, doubles);
        let case = Case {
            name,
            code: &code,
            data: &data,
            snap,
            flag_mask: flags,
        };
        let i = testkit::run_emulated32(&case, Mode::Interp, off)
            .unwrap_or_else(|f| panic!("{name} seed {seed}: interpreter faulted: {f:?}"));
        let ix = testkit::last_state();
        for (x87_carry, x87_pe_sticky, x87_vcache, x87_screen_run) in [
            (false, false, false, false),
            (true, false, false, false),
            (false, true, false, false),
            (true, true, false, false),
            (true, false, true, false),
            (true, true, true, false),
            (true, false, false, true),
            (true, true, true, true),
        ] {
            let cfg = Config {
                x87_carry,
                x87_pe_sticky,
                x87_vcache,
                x87_screen_run,
                ..off
            };
            let mut j = testkit::run_emulated32(&case, Mode::Jit, cfg)
                .unwrap_or_else(|f| panic!("{name} seed {seed}: JIT faulted: {f:?}"));
            let jx = testkit::last_state();
            // the x87 fast paths leave the host's sticky flags (PE, IE of an out-of-range FIST
            // that falls to the helper) in MXCSR: a superset is accepted, as in tests/x87_exact.rs
            if j.0.mxcsr & i.0.mxcsr & 0x3f == i.0.mxcsr & 0x3f {
                j.0.mxcsr = (j.0.mxcsr & !0x3f) | (i.0.mxcsr & 0x3f);
            }
            let d = testkit::diff(&i, &j, flags);
            assert!(
                d.is_empty(),
                "{name} seed {seed} x87_carry {x87_carry} x87_pe_sticky {x87_pe_sticky} x87_vcache {x87_vcache} x87_screen_run {x87_screen_run}: interpreter vs JIT:\n{d}"
            );
            assert_eq!(
                (format!("{:?}", ix.x87), ix.x87_cw_sw),
                (format!("{:?}", jx.x87), jx.x87_cw_sw),
                "{name} seed {seed} x87_carry {x87_carry} x87_pe_sticky {x87_pe_sticky} x87_vcache {x87_vcache} x87_screen_run {x87_screen_run}: x87 state"
            );
            assert_eq!(jx.bits32, 1, "{name}: still in 32-bit code");
        }
        let fi = testkit::run_emulated32(&case, Mode::Interp, Config::default());
        let fi_rip = testkit::last_state().rip;
        let fj = testkit::run_emulated32(&case, Mode::Jit, Config::default());
        let fj_rip = testkit::last_state().rip;
        match (fi, fj) {
            (Err(a), Err(b)) => assert_eq!(
                (a, fi_rip),
                (b, fj_rip),
                "{name} seed {seed} fp_exceptions on: interpreter vs JIT fault"
            ),
            (Ok(a), Ok(mut b)) => {
                if b.0.mxcsr & a.0.mxcsr & 0x3f == a.0.mxcsr & 0x3f {
                    b.0.mxcsr = (b.0.mxcsr & !0x3f) | (a.0.mxcsr & 0x3f);
                }
                let d = testkit::diff(&a, &b, flags);
                assert!(
                    d.is_empty(),
                    "{name} seed {seed} fp_exceptions on: interpreter vs JIT:\n{d}"
                );
            }
            (a, b) => panic!(
                "{name} seed {seed} fp_exceptions on: interpreter {:?} vs JIT {:?}",
                a.err(),
                b.err()
            ),
        }
    }
}

#[test]
fn integer_alu_and_flags() {
    if testkit::skip_i386() {
        return;
    }
    same(
        "alu",
        "add %ecx, %eax; adc %edx, %eax; sub %esi, %ecx; sbb %edi, %edx; imul %ecx, %edx; \
         shl $3, %eax; rol $7, %ecx; xor %ebp, %eax; neg %edx; lea 4(%eax,%ecx,2), %ebp; \
         movzbl %al, %esi; movswl %cx, %edi; bsf %eax, %ecx; cmp %edx, %ebp",
        ARITH_FLAGS & !0x10,
        &[],
        6,
    );
}

#[test]
fn stack_calls_and_returns_are_32_bit() {
    if testkit::skip_i386() {
        return;
    }
    same(
        "stack",
        "call 1f; jmp 2f; 1: push %eax; push %ecx; pop %edx; pop %eax; ret; 2: \
         push $0x12345678; pop %ebp; pushf; pop %ecx; and $0x8d5, %ecx",
        0,
        &[],
        3,
    );
}

#[test]
fn addresses_wrap_at_4_gib() {
    if testkit::skip_i386() {
        return;
    }
    // EBX + 0xfffffff0 + 16 is EBX again in 32-bit addressing, 4 GiB above it in 64-bit
    same(
        "wrap",
        "mov $-16, %eax; mov 16(%ebx,%eax), %ecx; mov %ecx, 0x100(%ebx); \
         lea -0x100(%ebx), %edx; mov $0x200, %eax; addl $5, (%edx,%eax); mov 0x100(%ebx), %ebp",
        0,
        &[],
        3,
    );
}

#[test]
fn string_moves() {
    if testkit::skip_i386() {
        return;
    }
    same(
        "string",
        "cld; mov $64, %ecx; rep movsb; mov $8, %ecx; rep stosl; std; mov $4, %ecx; \
         lea 0x10(%esi), %esi; lodsl; cld",
        0,
        &[],
        3,
    );
}

#[test]
fn sse_in_32_bit_code() {
    if testkit::skip_i386() {
        return;
    }
    same(
        "sse",
        "movups (%ebx), %xmm0; movups 16(%ebx), %xmm1; addps %xmm1, %xmm0; mulps %xmm0, %xmm1; \
         cvttps2dq %xmm1, %xmm2; movups %xmm2, 0x200(%ebx); pxor %xmm3, %xmm3; \
         movd 0x204(%ebx), %xmm3; paddd %xmm3, %xmm2",
        0,
        &[1.5, -2.25, 3.0e3, 0.125, 7.0, 1e-3],
        3,
    );
}

/// The x87 forms an i386 game's hot loops use (loads, arithmetic in each form, FXCH, stores,
/// integer conversions, compares through FNSTSW), all on the JIT's fast paths.
#[test]
fn x87_fast_paths() {
    if testkit::skip_i386() {
        return;
    }
    same(
        "x87",
        "fldl (%ebx); faddl 8(%ebx); fmull 16(%ebx); fldl 24(%ebx); fxch %st(1); \
         fsub %st(1), %st; fdivrl 32(%ebx); faddp; fstl 0x100(%ebx); fildl 0x40(%ebx); \
         fmul %st(1), %st; fistpl 0x108(%ebx); fld1; fldz; fucompp; fnstsw %ax; \
         flds 0x48(%ebx); fcomp %st(1); fnstsw %ax; mov %eax, %ecx; fstpl 0x110(%ebx)",
        0,
        &[
            1.25,
            -3.5,
            0.75,
            1e10,
            4.0,
            0.0,
            0.0,
            0.0,
            f64::from_bits(0x4000_0000_4040_0000),
        ],
        4,
    );
}

/// A Horner polynomial over an array (the shape of the hot x87 blocks in i386 games: a loop
/// that keeps a value in ST(0) and reads coefficients from memory).
#[test]
fn x87_loop() {
    if testkit::skip_i386() {
        return;
    }
    same(
        "horner",
        "mov $8, %ecx; fldz; 1: fmull (%ebx); faddl 8(%ebx,%ecx,8); dec %ecx; jnz 1b; \
         fstpl 0x200(%ebx); fldl 16(%ebx); fsqrt; fstpl 0x208(%ebx)",
        0,
        &[0.5, 1.0, 2.0, -3.0, 4.0, 0.25, 0.125, -0.5, 1.5, 2.5],
        2,
    );
}

/// A fault in 32-bit generated code: a page fault at the instruction, its address as the guest
/// computed it (an address formed past 4 GiB is the wrapped one).
#[test]
fn faults_report_32_bit_addresses() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    for (body, addr) in [
        ("nop; mov $0x10, %eax; mov (%eax), %ecx", 0x10u64),
        // 0xfffffff0 + 0x30 wraps to 0x20
        ("nop; mov $0xfffffff0, %eax; mov 0x30(%eax), %ecx", 0x20),
    ] {
        let code = code32(body);
        let data = vec![0u8; 64];
        let mut rng = Rng(7);
        let case = Case {
            name: "fault",
            code: &code,
            data: &data,
            snap: snap32(&mut rng),
            flag_mask: 0,
        };
        // generated code catches guest faults; the bare interpreter does not (tests/jit.rs)
        let r = testkit::run_emulated32(&case, Mode::Jit, Config::default());
        assert_eq!(r.err(), Some(Fault::PageFault), "{body}");
        let c = testkit::last_state();
        assert_eq!(c.fault_addr, addr, "{body}: fault address");
        // the faulting MOV starts after the NOP (1 byte) and the MOV imm32 (5 bytes)
        assert_eq!(c.rip, w.code + 6, "{body}: RIP at the instruction");
    }
}

/// Runs of x87 fast paths with a deep stack (`Config::x87_carry` keeps CS, TOP and the tags
/// in registers between them; a stale TOP after a push reads a valid register here, where an
/// empty one would only have taken the slow path): the cost model's kernels.
#[test]
fn x87_carried_runs() {
    if testkit::skip_i386() {
        return;
    }
    let row = |r: u32| {
        format!(
            "flds (%esi); fmuls {a}(%ebx); flds 4(%esi); fmuls {b}(%ebx); faddp; \
             flds 8(%esi); fmuls {c}(%ebx); faddp; fadds {d}(%ebx); fstps {o}(%edi)",
            a = 16 * r,
            b = 16 * r + 4,
            c = 16 * r + 8,
            d = 16 * r + 12,
            o = 4 * r
        )
    };
    let doubles = [1.5, -2.25, 0.75, 3.0, 0.125, -1.0, 2.5, 0.375, 1e3, -4.5];
    same(
        "transform",
        &format!("{}; {}; {}", row(0), row(1), row(2)),
        0,
        &doubles,
        3,
    );
    same(
        "mix",
        "fldl (%ebx); fld %st(0); fmul %st(1), %st; fxch %st(1); fmull 8(%ebx); faddp; \
         fld %st(0); fchs; fabs; fmulp; fld1; fldz; faddp; fmulp; fstl 0x200(%ebx); \
         fldl 16(%ebx); fld %st(1); fsubp; fstpl 0x208(%ebx); fstpl 0x210(%ebx)",
        0,
        &doubles,
        3,
    );
}

/// Carried runs whose middle takes slow paths (infinities, NaNs, zeros, denormals, an empty
/// register): the tails' helper runs between instructions that keep CS/TOP/tags and stack
/// copies in registers (`Config::x87_carry`, `x87_vcache`), which must reload them.
#[test]
fn x87_runs_through_slow_paths() {
    if testkit::skip_i386() {
        return;
    }
    let body = "fldl (%ebx); fldl 8(%ebx); fmul %st(1), %st; faddl 16(%ebx); fxch %st(1); \
                fdivl 24(%ebx); fld %st(1); fsubp; fchs; fmull 32(%ebx); fadd %st(1), %st; \
                fstl 0x200(%ebx); fcoml 40(%ebx); fnstsw %ax; fstpl 0x208(%ebx); fstpl 0x210(%ebx); \
                faddl 48(%ebx); fstpl 0x218(%ebx)";
    let specials = [
        f64::INFINITY,
        f64::NAN,
        0.0,
        -0.0,
        f64::from_bits(1),
        f64::MIN_POSITIVE,
    ];
    for (k, &v) in specials.iter().enumerate() {
        let mut d = vec![1.5, -2.25, 0.75, 3.0, 0.125, -1.0, 2.5];
        d[k % 7] = v;
        d[(k + 3) % 7] = specials[(k + 1) % specials.len()];
        same("slow", body, 0, &d, 2);
    }
}

/// `Config::x87_pe_sticky` on FST m32: an inexact FSTS followed by an FLD (which replaces C1)
/// with SW.PE still clear (FNINIT) must set PE; the sticky skip applies only once PE is set.
#[test]
fn x87_fsts_sets_pe_when_clear() {
    if testkit::skip_i386() {
        return;
    }
    let body = "fninit; fldcw 120(%ebx); fldl (%ebx); fsts 0x200(%ebx); fldl 8(%ebx); \
                fnstsw %ax; fstpl 0x208(%ebx); fstpl 0x210(%ebx)";
    for cw in [CW53, CW24, CW53_UP] {
        let mut d = vec![1.1, 2.0];
        d.extend([0.0; 13]);
        d.push(cw);
        same("fsts-pe", body, 0, &d, 2);
    }
}

/// `Config::x87_pe_sticky` with PE unmasked: an environment (FLDENV) whose SW.PE is set but ES
/// clear, then an inexact FMUL followed by an FLD1 (which replaces C1). The FMUL must still
/// raise the unmasked PE (ES); the sticky skip applies only with PM set.
#[test]
fn x87_sticky_pe_needs_pm() {
    if testkit::skip_i386() {
        return;
    }
    let body = "fldenv 0x100(%ebx); fldl (%ebx); fmull 8(%ebx); fld1; fnstsw %ax; \
                fstpl 0x200(%ebx); fstpl 0x208(%ebx)";
    for cw in [0x025fu64, 0x005f] {
        let mut d = vec![1.1, 3.3];
        d.extend([0.0; 30]);
        d.push(f64::from_bits(0x0020 << 32 | cw));
        d.push(f64::from_bits(0xffff));
        d.extend([0.0; 2]);
        same("sticky-pm", body, 0, &d, 2);
    }
}

/// An FSIN in the middle of a carried run: the trig kernel uses v24-v27, so the stack copies
/// (`Config::x87_vcache`) must be forgotten across it.
#[test]
fn x87_fsin_inside_a_run() {
    if testkit::skip_i386() {
        return;
    }
    let body = "fldl (%ebx); fldl 8(%ebx); fmul %st(1), %st; fld %st(1); fsin; \
                fadd %st(1), %st; fmul %st(2), %st; fxch %st(1); fsin; faddp; fmulp; \
                fstpl 0x200(%ebx)";
    same("fsin", body, 0, &[0.5, -0.75], 3);
    same("fsin", body, 0, &[1.25, 0.3], 3);
}

/// `Config::x87_screen_run`: a run of arithmetic with no store in between, a special operand
/// (NaN, two NaNs, infinities, zeros, a double subnormal, results that overflow or underflow
/// the double range, a zero divisor) at each position, under 53-, 24- and 64-bit precision,
/// round up and unmasked exceptions: the first pass's FPSR check must roll back to the second
/// pass whenever a screen would have taken its out-of-line path.
#[test]
fn x87_screen_specials() {
    if testkit::skip_i386() {
        return;
    }
    let body = "fldcw 120(%ebx); fldl (%ebx); fmull 8(%ebx); faddl 16(%ebx); fldl 24(%ebx); \
                fdivr %st(1), %st; fsubl 32(%ebx); fmulp; fdivl 40(%ebx); faddl 48(%ebx); \
                fstpl 0x200(%ebx); fnstsw %ax";
    // (the run's last C1 read by FNSTSW: the second pass must not take it as dead)
    let body2 = "fldcw 120(%ebx); fldl (%ebx); fmull 8(%ebx); faddl 16(%ebx); fldl 24(%ebx); \
                 fdivr %st(1), %st; fsubl 32(%ebx); fmulp; fdivl 40(%ebx); faddl 48(%ebx); \
                 fnstsw %ax; fstpl 0x200(%ebx)";
    let nan2 = f64::from_bits(0x7ff8_0000_0000_1234);
    let specials = [
        f64::NAN,
        nan2,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        f64::from_bits(3),
        1e300,
        1e-300,
        f64::MIN_POSITIVE,
    ];
    let runs0 = vmmate_x86::jit::X87_SCREEN_RUNS.load(std::sync::atomic::Ordering::Relaxed);
    let rb0 = vmmate_x86::jit::X87_SCREEN_ROLLBACKS.load(std::sync::atomic::Ordering::Relaxed);
    for cw in [
        CW53,
        CW24,
        f64::from_bits(0x037f),
        CW53_UP,
        f64::from_bits(0x0270),
    ] {
        for k in 0..7 {
            for (n, &v) in specials.iter().enumerate() {
                let mut d = vec![1.25, -2.5, 0.75, 3.0, 0.125, -1.5, 2.25];
                d[k] = v;
                if n == 1 {
                    d[(k + 1) % 7] = f64::NAN;
                }
                d.extend([0.0; 8]);
                d.push(cw);
                for b in [body, body2] {
                    same("screen", b, 0, &d, 1);
                    same_as_per_op(b, &d);
                }
            }
        }
    }
    let runs = vmmate_x86::jit::X87_SCREEN_RUNS.load(std::sync::atomic::Ordering::Relaxed);
    let rb = vmmate_x86::jit::X87_SCREEN_ROLLBACKS.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "screen: runs {} rollbacks {} retries {}",
        runs - runs0,
        rb - rb0,
        vmmate_x86::jit::X87_SCREEN_RETRIES.load(std::sync::atomic::Ordering::Relaxed)
    );
    assert!(runs > runs0, "no screened run translated");
    assert!(rb > rb0, "no rollback taken");
}

/// The JIT with `Config::x87_screen_run` against the same JIT without it (carry, pe_sticky and
/// vcache on in both): the whole state, MXCSR exactly (the first pass's host flags must not
/// reach it after a rollback; [`same`] accepts a superset). Without exception delivery
/// (`Config::fp_exceptions` off), as [`same`]'s lever matrix: the screen's model, where an
/// unmasked exception only sets ES ([`same`] compares the delivery-on executors).
fn same_as_per_op(body: &str, doubles: &[f64]) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code32(body);
    let mut rng = Rng(0x1386_0001);
    let snap = snap32(&mut rng);
    let data = data32(&mut rng, doubles);
    let case = Case {
        name: "per-op",
        code: &code,
        data: &data,
        snap,
        flag_mask: 0,
    };
    let mut got = Vec::new();
    for x87_screen_run in [false, true] {
        let cfg = Config {
            x87_carry: true,
            x87_pe_sticky: true,
            x87_vcache: true,
            x87_screen_run,
            fp_exceptions: vmmate_x86::fpx::Switch::Off,
            ..Config::default()
        };
        let r = testkit::run_emulated32(&case, Mode::Jit, cfg).expect("jit");
        let x = testkit::last_state();
        got.push((r, format!("{:?}", x.x87), x.x87_cw_sw));
    }
    let d = testkit::diff(&got[0].0, &got[1].0, 0);
    assert!(d.is_empty(), "{body} {doubles:?}: screen vs per op:\n{d}");
    assert_eq!(
        got[0].0.0.mxcsr, got[1].0.0.mxcsr,
        "{body} {doubles:?}: MXCSR"
    );
    assert_eq!(
        (&got[0].1, got[0].2),
        (&got[1].1, got[1].2),
        "{body} {doubles:?}: x87 state"
    );
}

/// `Config::x87_screen_run`: MXCSR flags set before a run survive it, and a clean run takes no
/// rollback (with IE/ZE/OE/UE already set, the run goes to its second pass at once; with PE or
/// nothing set, the first pass runs).
#[test]
fn x87_screen_keeps_mxcsr_flags() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let body = "fldcw 120(%ebx); fldl (%ebx); fmull 8(%ebx); faddl 16(%ebx); fmull 24(%ebx); \
                fstpl 0x200(%ebx)";
    let code = code32(body);
    let _g = testkit::lock();
    let runs0 = vmmate_x86::jit::X87_SCREEN_RUNS.load(std::sync::atomic::Ordering::Relaxed);
    for mxcsr in [0x1f80u64, 0x1fa0, 0x1f81, 0x1fbf, 0x1f9d] {
        let mut rng = Rng(0x5c4e + mxcsr);
        let mut snap = snap32(&mut rng);
        snap.mxcsr = mxcsr;
        let mut d = vec![1.5, 2.0, 0.25, 4.0];
        d.extend([0.0; 11]);
        d.push(CW53);
        let data = data32(&mut rng, &d);
        let case = Case {
            name: "mxcsr",
            code: &code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let i = testkit::run_emulated32(&case, Mode::Interp, Config::default()).expect("interp");
        let rb0 = vmmate_x86::jit::X87_SCREEN_ROLLBACKS.load(std::sync::atomic::Ordering::Relaxed);
        let sk0 = vmmate_x86::jit::X87_SCREEN_SKIPS.load(std::sync::atomic::Ordering::Relaxed);
        let cfg = Config {
            x87_carry: true,
            x87_screen_run: true,
            ..Config::default()
        };
        let j = testkit::run_emulated32(&case, Mode::Jit, cfg).expect("jit");
        let rb = vmmate_x86::jit::X87_SCREEN_ROLLBACKS.load(std::sync::atomic::Ordering::Relaxed);
        let sk = vmmate_x86::jit::X87_SCREEN_SKIPS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(rb, rb0, "MXCSR {mxcsr:#x}: a clean run rolled back");
        // (IE/ZE/OE/UE preset: the run skips its first pass, counted apart from rollbacks)
        assert_eq!(sk > sk0, mxcsr & 0xd != 0, "MXCSR {mxcsr:#x}: entry skips");
        assert_eq!(
            j.0.mxcsr & 0x3f & i.0.mxcsr,
            i.0.mxcsr & 0x3f,
            "MXCSR {mxcsr:#x}: flags lost ({:#x})",
            j.0.mxcsr
        );
        assert_eq!(j.1, i.1, "MXCSR {mxcsr:#x}: data");
    }
    let runs = vmmate_x86::jit::X87_SCREEN_RUNS.load(std::sync::atomic::Ordering::Relaxed);
    assert!(runs > runs0, "no screened run translated");
}

/// `Config::x87_screen_run`: a slow path no host flag shows. At 24-bit precision, f64::MAX rounds
/// up to 2^1024 (finite in the x87's exponent range, no OFC); round24's carry check takes the slow
/// tail, which in a first pass must roll back to the per-op code.
#[test]
fn x87_screen_slow_tail_rolls_back() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let body = "fldcw 120(%ebx); fldl (%ebx); fmull 8(%ebx); fmull 16(%ebx); fstpl 0x200(%ebx)";
    let code = code32(body);
    let _g = testkit::lock();
    let mut rng = Rng(0x2b1d);
    let snap = snap32(&mut rng);
    let mut d = vec![f64::MAX, 1.0, 0.5];
    d.extend([0.0; 12]);
    d.push(CW24);
    let data = data32(&mut rng, &d);
    let case = Case {
        name: "slow-tail",
        code: &code,
        data: &data,
        snap,
        flag_mask: 0,
    };
    let i = testkit::run_emulated32(&case, Mode::Interp, Config::default()).expect("interp");
    for screen in [false, true] {
        let cfg = Config {
            x87_carry: true,
            x87_screen_run: screen,
            ..Config::default()
        };
        let rb0 = vmmate_x86::jit::X87_SCREEN_ROLLBACKS.load(std::sync::atomic::Ordering::Relaxed);
        let j = testkit::run_emulated32(&case, Mode::Jit, cfg).expect("jit");
        let rb = vmmate_x86::jit::X87_SCREEN_ROLLBACKS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(rb > rb0, screen, "screen {screen}: rollbacks");
        assert_eq!(j.1, i.1, "screen {screen}: data");
        assert_eq!(j.0.mxcsr & 0x3f, i.0.mxcsr & 0x3f, "screen {screen}: MXCSR");
    }
}

/// `Config::x87_screen_run`: a page fault on a memory operand inside a run whose earlier
/// arithmetic met an infinity (its first pass computed C1/PE wrongly): the fault is raised from
/// the second pass, with the state the per-op code gives.
#[test]
fn x87_screen_fault_in_run() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let body = "fldcw 120(%ebx); mov $0x10, %eax; fldl (%ebx); fmull 8(%ebx); faddl 16(%ebx); \
                faddl (%eax); fmull 24(%ebx); fstpl 0x200(%ebx)";
    let code = code32(body);
    let _g = testkit::lock();
    for d1 in [f64::INFINITY, 3.0, f64::NAN] {
        let mut rng = Rng(0xfa17);
        let snap = snap32(&mut rng);
        let mut d = vec![1.5, d1, 0.25, 4.0];
        d.extend([0.0; 11]);
        d.push(CW53);
        let data = data32(&mut rng, &d);
        let case = Case {
            name: "screen-fault",
            code: &code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let mut want = None;
        for screen in [false, true] {
            let cfg = Config {
                x87_carry: true,
                x87_screen_run: screen,
                ..Config::default()
            };
            let rb0 =
                vmmate_x86::jit::X87_SCREEN_ROLLBACKS.load(std::sync::atomic::Ordering::Relaxed);
            let r = testkit::run_emulated32(&case, Mode::Jit, cfg);
            assert_eq!(r.err(), Some(Fault::PageFault), "{d1} screen {screen}");
            let rb =
                vmmate_x86::jit::X87_SCREEN_ROLLBACKS.load(std::sync::atomic::Ordering::Relaxed);
            // (the host fault inside the first pass rolls back)
            assert_eq!(rb > rb0, screen, "{d1} screen {screen}: rollbacks");
            let c = testkit::last_state();
            let got = (
                format!("{:?}", c.x87),
                c.x87_cw_sw,
                c.rip,
                c.fault_addr,
                c.mxcsr & 0x3f,
            );
            match &want {
                None => want = Some(got),
                Some(w) => assert_eq!(&got, w, "{d1}: fault state with the screen"),
            }
        }
    }
}

/// The control word at 120(%ebx) of [`same`]'s data (doubles[15]): 53-bit, 24-bit precision; round up.
const CW53: f64 = f64::from_bits(0x027f);
const CW24: f64 = f64::from_bits(0x007f);
const CW53_UP: f64 = f64::from_bits(0x0a7f);

/// `Config::x87_pe_sticky`: inexact arithmetic with SW.PE already set (the first FMUL sets it) at 24-
/// and 53-bit precision and a directed RC, each op followed by one that replaces C1, and a
/// last one whose C1 nothing replaces (FNSTSW reads it).
#[test]
fn x87_sticky_pe_runs() {
    if testkit::skip_i386() {
        return;
    }
    let body = "fldcw 120(%ebx); fldl (%ebx); fmull 8(%ebx); fldl 16(%ebx); fmul %st(1), %st; \
                faddp; fdivrl 24(%ebx); fldl 32(%ebx); fsubrp; fxch %st(1); fadd %st(1), %st; \
                fstpl 0x200(%ebx); fmull 40(%ebx); fstl 0x208(%ebx); fsts 0x218(%ebx); fmull 48(%ebx); fnstsw %ax; \
                fstpl 0x210(%ebx)";
    let base = [1.1, 3.3, -0.7, 9.1, 2.9, 0.3, -1.7, 0.0];
    for cw in [CW53, CW24, CW53_UP] {
        let mut d = base.to_vec();
        d.extend([0.0; 7]);
        d.push(cw);
        same("sticky", body, 0, &d, 3);
    }
}

/// [`Config::x87_pe_sticky`]'s premise in the interpreter: every form `x87::writes_c1` names
/// replaces C1, whatever C1 was (set and cleared through FNSTENV/FLDENV with the stack as it
/// is), for normal, NaN, infinite and missing operands.
#[test]
fn c1_writers_replace_c1() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    // (the empty form first: the control, whose C1 must follow what FLDENV set)
    let forms = [
        "",
        "flds 0x48(%ebx)",
        "fildl 0x48(%ebx)",
        "fld1",
        "fld %st(1)",
        "fsts 0x300(%ebx)",
        "fstpl 0x300(%ebx)",
        "fistl 0x300(%ebx)",
        "fistpll 0x300(%ebx)",
        "fst %st(2)",
        "fxch %st(1)",
        "fchs",
        "fabs",
        "fadd %st(1), %st",
        "fmulp",
        "fdivs 0x48(%ebx)",
        "fsubrl 0x50(%ebx)",
        "fcoms 0x48(%ebx)",
        "fucompp",
        "fcomip %st(1), %st",
    ];
    let stacks = [
        "fldl 8(%ebx); fldl (%ebx)",
        "fldl 16(%ebx); fldl (%ebx)",
        "fldl 24(%ebx); fldl 8(%ebx)",
        "",
    ];
    let mut data = vec![0u8; 0x1000];
    for (k, v) in [1.1f64, 3.3e-3, f64::NAN, f64::INFINITY].iter().enumerate() {
        data[8 * k..8 * k + 8].copy_from_slice(&v.to_le_bytes());
    }
    data[0x48..0x4c].copy_from_slice(&1.7f32.to_le_bytes());
    data[0x50..0x58].copy_from_slice(&(-2.3f64).to_le_bytes());
    data[0x3f0..0x3f2].copy_from_slice(&0x27fu16.to_le_bytes());
    for form in forms {
        for stack in stacks {
            let mut c1 = Vec::new();
            for set in ["orl $0x200, 0x384(%ebx)", "andl $-0x201, 0x384(%ebx)"] {
                let code = code32(&format!(
                    "fldcw 0x3f0(%ebx); {stack}{}fnstenv 0x380(%ebx); {set}; fldenv 0x380(%ebx); {form}",
                    if stack.is_empty() { "" } else { "; " }
                ));
                let mut s = Snap {
                    rflags: 0x202,
                    mxcsr: 0x1f80,
                    ..Snap::default()
                };
                s.gpr[3] = w.data;
                s.gpr[4] = w.data + 0x8000;
                let case = Case {
                    name: "c1",
                    code: &code,
                    data: &data,
                    snap: s,
                    flag_mask: 0,
                };
                testkit::run_emulated32(&case, Mode::Interp, Config::default())
                    .unwrap_or_else(|f| panic!("{form} after {stack:?}: {f:?}"));
                c1.push(testkit::last_state().x87_cw_sw >> (16 + 9) & 1);
            }
            if form.is_empty() {
                assert_eq!(c1, [1, 0], "FLDENV after {stack:?} sets C1");
                continue;
            }
            assert_eq!(
                c1[0], c1[1],
                "{form} after {stack:?}: C1 depends on the C1 before"
            );
        }
    }
}

/// The x87 cost model's kernels (x86-emulator.md 10.43): vertex-transform x87 code in a loop of
/// `X87_BENCH_ITERS` iterations (ECX), run once in the JIT with `Config::x87_carry` as
/// `X87_BENCH_CARRY`, `Config::x87_pe_sticky` as `X87_BENCH_PE_STICKY`, `Config::x87_vcache`
/// as `X87_BENCH_VCACHE` and `Config::x87_screen_run` as `X87_BENCH_SCREEN` (1: on), the control
/// word as `X87_BENCH_CW` (hex, default 27f) and the helper profile printed with
/// `X87_BENCH_HELPERS=1`. Under qemu-aarch64 with TCG plugins (libinsn, libmem) the host
/// instructions and loads per iteration are the difference of two runs with different
/// iteration counts (scripts/x86-linux-jit-tests.sh --x87-bench). Prints the outputs' bits,
/// which must not depend on the switch. ESI and EDI point at the vertex and the outputs.
#[test]
#[ignore]
fn x87_bench() {
    if testkit::skip_i386() {
        return;
    }
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let iters: u64 = env("X87_BENCH_ITERS", "1000")
        .parse()
        .expect("X87_BENCH_ITERS");
    let x87_carry = env("X87_BENCH_CARRY", "0") == "1";
    let x87_pe_sticky = env("X87_BENCH_PE_STICKY", "0") == "1";
    let x87_vcache = env("X87_BENCH_VCACHE", "0") == "1";
    let x87_screen_run = env("X87_BENCH_SCREEN", "0") == "1";
    let kernel = env("X87_BENCH_KERNEL", "transform");
    // a 3x4 float matrix at EBX, a vertex at ESI (EBX + 0x400), outputs at EDI (EBX + 0x800);
    // control word 0x27f (Windows' default: 53-bit precision, all exceptions masked)
    let row = |r: u32| {
        format!(
            "flds (%esi); fmuls {a}(%ebx); flds 4(%esi); fmuls {b}(%ebx); faddp; \
             flds 8(%esi); fmuls {c}(%ebx); faddp; fadds {d}(%ebx); fstps {o}(%edi)",
            a = 16 * r,
            b = 16 * r + 4,
            c = 16 * r + 8,
            d = 16 * r + 12,
            o = 4 * r
        )
    };
    let srow = |r: u32| {
        format!(
            "movss (%esi), %xmm0; mulss {a}(%ebx), %xmm0; movss 4(%esi), %xmm1; \
             mulss {b}(%ebx), %xmm1; addss %xmm1, %xmm0; movss 8(%esi), %xmm1; \
             mulss {c}(%ebx), %xmm1; addss %xmm1, %xmm0; addss {d}(%ebx), %xmm0; \
             movss %xmm0, {o}(%edi)",
            a = 16 * r,
            b = 16 * r + 4,
            c = 16 * r + 8,
            d = 16 * r + 12,
            o = 4 * r
        )
    };
    let body = match kernel.as_str() {
        // 30 x87 instructions: a vertex through a 3x4 matrix
        "transform" => format!("{}; {}; {}", row(0), row(1), row(2)),
        // the same in scalar SSE (what the code would be compiled for SSE): the floor
        "sse" => format!("{}; {}; {}", srow(0), srow(1), srow(2)),
        // a dependent chain through ST(0): 8 FADD m64
        "accum" => "fldz; faddl 0x40(%ebx); faddl 0x48(%ebx); faddl 0x50(%ebx); \
                    faddl 0x58(%ebx); faddl 0x60(%ebx); faddl 0x68(%ebx); faddl 0x70(%ebx); \
                    faddl 0x78(%ebx); fstpl 0x10(%edi)"
            .to_string(),
        // register forms: FLD ST(i), FXCH, FMUL ST(i), FCHS, FABS, FST
        "mix" => "fldl 0x40(%ebx); fld %st(0); fmul %st(1), %st; fxch %st(1); \
                  fmull 0x48(%ebx); faddp; fld %st(0); fchs; fabs; fmulp; fstl 0x18(%edi); \
                  fstpl 0x20(%edi)"
            .to_string(),
        // any other body (`body:<asm>`, "; " between instructions): pricing one form by the
        // difference of two bodies
        k if k.starts_with("body:") => k["body:".len()..].to_string(),
        k => panic!("X87_BENCH_KERNEL {k}: transform, sse, accum, mix or body:<asm>"),
    };
    let code = code32(&format!("fldcw 0x3f0(%ebx); 1: {body}; dec %ecx; jnz 1b"));
    let mut data = vec![0u8; 0x1000];
    for k in 0..12 {
        let v = 0.25 + k as f32 * 0.125;
        data[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
    }
    for (k, v) in [1.5f32, -2.0, 0.75].iter().enumerate() {
        data[0x400 + 4 * k..0x404 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    for k in 0..8 {
        let v = 1.0 + k as f64 / 3.0;
        data[0x40 + 8 * k..0x48 + 8 * k].copy_from_slice(&v.to_le_bytes());
    }
    let cw = u16::from_str_radix(&env("X87_BENCH_CW", "27f"), 16).expect("X87_BENCH_CW: hex");
    data[0x3f0..0x3f2].copy_from_slice(&cw.to_le_bytes());
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[6] = w.data + 0x400;
    s.gpr[7] = w.data + 0x800;
    let case = Case {
        name: "x87_bench",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0,
    };
    let cfg = Config {
        x87_carry,
        x87_pe_sticky,
        x87_vcache,
        x87_screen_run,
        ..Config::default()
    };
    let helpers = env("X87_BENCH_HELPERS", "0") == "1";
    vmmate_x86::jit::HELPER_PROFILE.store(helpers, std::sync::atomic::Ordering::SeqCst);
    let (_, out) = testkit::run_emulated32(&case, Mode::Jit, cfg).expect("bench run");
    if helpers {
        eprintln!("x87_bench helpers: {:?}", vmmate_x86::jit::helper_profile());
    }
    let bits: Vec<u64> = out[0x800..0x828]
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    eprintln!("x87_bench {kernel} iters {iters} carry {x87_carry}: {bits:x?}");
}
