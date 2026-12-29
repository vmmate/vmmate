//! Unmasked x86 floating-point exceptions (audit D4): #XM for SSE, #MF for x87, with
//! `Config::fp_exceptions` on. The expected values are a CPU's: the cases and results of
//! hw-xm.c on an AMD EPYC, extended by
//! the lane's own measurements with the same program. Each body runs in the interpreter and in
//! the JIT, whose run loop interprets while an exception is unmasked.
//!
//! ```text
//! export CARGO_TARGET_DIR=target/pregate-x86 \
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-Ctarget-cpu=apple-m1 -Ctarget-feature=-sb,-ssbs,-frintts'
//! cargo test -p vmmate-x86 --target aarch64-unknown-linux-gnu --test fp_exceptions --no-run
//! cd crates/vmmate-x86 && qemu-aarch64 -cpu neoverse-v1,sve=off -L /usr/aarch64-linux-gnu \
//!   ../../target/pregate-x86/aarch64-unknown-linux-gnu/debug/deps/fp_exceptions-<hash>
//! ```

use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

const SNAN: u32 = 0x7fa0_0000;
const QNAN: u32 = 0x7fc0_0000;
const DEN: u32 = 1;
/// 3e38f and the smallest normal, hw-xm.c's `big` and `minn`.
const BIG: u32 = 0x7f61_b1e6;
const MINN: u32 = 0x0080_0000;

fn f(v: f32) -> u32 {
    v.to_bits()
}

fn ps(v: [u32; 4]) -> [u64; 2] {
    [
        v[0] as u64 | (v[1] as u64) << 32,
        v[2] as u64 | (v[3] as u64) << 32,
    ]
}

fn pd(v: [f64; 2]) -> [u64; 2] {
    [v[0].to_bits(), v[1].to_bits()]
}

fn asm(body: &str) -> Vec<u8> {
    let src = format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .unwrap_or_else(|e| panic!("assemble: {e}\n{src}"))
        .func("p")
        .to_vec()
}

/// One measured SSE case: the instruction, XMM0, XMM1, RAX and MXCSR before; whether the CPU
/// faulted and MXCSR after (in the fault's context, or after the instruction).
struct Sse {
    name: &'static str,
    insn: &'static str,
    x0: [u64; 2],
    x1: [u64; 2],
    rax: u64,
    mx: u32,
    fault: bool,
    mx_out: u32,
    /// XMM0 after an instruction that did not fault.
    out: Option<[u64; 2]>,
}

/// The state after running `s` with the switch as given: the fault, MXCSR, XMM0, RAX, the
/// arithmetic flags and how far RIP moved.
fn run_sse(s: &Sse, mode: Mode, switch: Switch) -> (Option<Fault>, u32, [u64; 2], u64, u64, u64) {
    let code = asm(&format!("xor %ecx,%ecx; cmp $1,%ecx; {}; nop", s.insn));
    let mut snap = Snap {
        gpr: [0; 16],
        rflags: 0x202,
        mxcsr: s.mx as u64,
        xmm: [[0; 2]; 16],
    };
    snap.gpr[0] = s.rax;
    snap.gpr[7] = testkit::window().data;
    snap.xmm[0] = s.x0;
    snap.xmm[1] = s.x1;
    let case = Case {
        name: s.name,
        code: &code,
        data: &[0u8; 64],
        snap,
        flag_mask: 0x8d5,
    };
    let cfg = Config {
        fp_exceptions: switch,
        exact_de: true,
        ..Config::default()
    };
    let r = testkit::run_emulated(&case, mode, cfg);
    let c = testkit::last_state();
    (
        r.err(),
        c.mxcsr,
        c.xmm[0],
        c.gpr[0],
        c.rflags() & 0x8d5,
        c.rip - testkit::window().code,
    )
}

fn sse_cases() -> Vec<Sse> {
    let one = |a: u32, b: u32| {
        (
            ps([a, f(7.0), f(7.0), f(7.0)]),
            ps([b, f(1.0), f(1.0), f(1.0)]),
        )
    };
    let mut v = Vec::new();
    let mut add = |name, insn, (x0, x1): ([u64; 2], [u64; 2]), rax, mx, fault, mx_out, out| {
        v.push(Sse {
            name,
            insn,
            x0,
            x1,
            rax,
            mx,
            fault,
            mx_out,
            out,
        })
    };
    let lo = |a: u32| Some(ps([a, f(7.0), f(7.0), f(7.0)]));
    let div4 = (
        ps([f(1.0), f(1.0), f(0.0), f(8.0)]),
        ps([f(3.0), f(0.0), f(0.0), f(2.0)]),
    );
    add(
        "divss 1/0 masked",
        "divss %xmm1,%xmm0",
        one(f(1.0), 0),
        0,
        0x1f80,
        false,
        0x1f84,
        lo(0x7f80_0000),
    );
    add(
        "divss 1/0 ZM=0",
        "divss %xmm1,%xmm0",
        one(f(1.0), 0),
        0,
        0x1d80,
        true,
        0x1d84,
        None,
    );
    add(
        "divss 1/0 ZM=0 flags preset",
        "divss %xmm1,%xmm0",
        one(f(1.0), 0),
        0,
        0x1dbf,
        true,
        0x1dbf,
        None,
    );
    add(
        "divss 0/0 IM=0",
        "divss %xmm1,%xmm0",
        one(0, 0),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "divss 0/0 ZM=0 (IE masked)",
        "divss %xmm1,%xmm0",
        one(0, 0),
        0,
        0x1d80,
        false,
        0x1d81,
        lo(0xffc0_0000),
    );
    add(
        "divss 1/3 PM=0",
        "divss %xmm1,%xmm0",
        one(f(1.0), f(3.0)),
        0,
        0x0f80,
        true,
        0x0fa0,
        None,
    );
    add(
        "divss 1/3 mxcsr 1900",
        "divss %xmm1,%xmm0",
        one(f(1.0), f(3.0)),
        0,
        0x1900,
        false,
        0x1920,
        lo(0x3eaa_aaab),
    );
    add(
        "mulss big*big OM=0",
        "mulss %xmm1,%xmm0",
        one(BIG, BIG),
        0,
        0x1b80,
        true,
        0x1ba8,
        None,
    );
    add(
        "mulss big*big OM=0 PM=0",
        "mulss %xmm1,%xmm0",
        one(BIG, BIG),
        0,
        0x0b80,
        true,
        0x0ba8,
        None,
    );
    add(
        "mulss min*0.5 UM=0 (exact tiny)",
        "mulss %xmm1,%xmm0",
        one(MINN, f(0.5)),
        0,
        0x1780,
        true,
        0x1790,
        None,
    );
    add(
        "mulss min*0.5 masked (exact)",
        "mulss %xmm1,%xmm0",
        one(MINN, f(0.5)),
        0,
        0x1f80,
        false,
        0x1f80,
        lo(0x0040_0000),
    );
    add(
        "mulss min*0.3 UM=0 (inexact)",
        "mulss %xmm1,%xmm0",
        one(MINN, f(0.3)),
        0,
        0x1780,
        true,
        0x1790,
        None,
    );
    add(
        "mulss min*0.3 UM=0 FTZ",
        "mulss %xmm1,%xmm0",
        one(MINN, f(0.3)),
        0,
        0x9780,
        true,
        0x9790,
        None,
    );
    add(
        "mulss min*0.3 PM=0 FTZ (UE masked)",
        "mulss %xmm1,%xmm0",
        one(MINN, f(0.3)),
        0,
        0x8f80,
        true,
        0x8fb0,
        None,
    );
    add(
        "addss den+1 DM=0",
        "addss %xmm1,%xmm0",
        one(DEN, f(1.0)),
        0,
        0x1e80,
        true,
        0x1e82,
        None,
    );
    add(
        "addss den+1 DM=0 DAZ",
        "addss %xmm1,%xmm0",
        one(DEN, f(1.0)),
        0,
        0x1ec0,
        false,
        0x1ec0,
        lo(f(1.0)),
    );
    add(
        "divss den/0 DM=0 ZM=0",
        "divss %xmm1,%xmm0",
        one(DEN, 0),
        0,
        0x1c80,
        true,
        0x1c84,
        None,
    );
    add(
        "divss den/0 masked",
        "divss %xmm1,%xmm0",
        one(DEN, 0),
        0,
        0x1f80,
        false,
        0x1f84,
        lo(0x7f80_0000),
    );
    add(
        "divss den/0 DM=0 ZM=1",
        "divss %xmm1,%xmm0",
        one(DEN, 0),
        0,
        0x1e80,
        false,
        0x1e84,
        lo(0x7f80_0000),
    );
    add(
        "addss snan+1 IM=0",
        "addss %xmm1,%xmm0",
        one(SNAN, f(1.0)),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "addss qnan+1 IM=0",
        "addss %xmm1,%xmm0",
        one(QNAN, f(1.0)),
        0,
        0x1f00,
        false,
        0x1f00,
        lo(QNAN),
    );
    add(
        "addss snan+den DM=0 IM=1",
        "addss %xmm1,%xmm0",
        one(SNAN, DEN),
        0,
        0x1e80,
        false,
        0x1e81,
        lo(0x7fe0_0000),
    );
    add(
        "sqrtss -1 IM=0",
        "sqrtss %xmm1,%xmm0",
        one(f(5.0), f(-1.0)),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "comiss 1,qnan IM=0",
        "comiss %xmm1,%xmm0",
        one(f(1.0), QNAN),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "ucomiss 1,snan IM=0",
        "ucomiss %xmm1,%xmm0",
        one(f(1.0), SNAN),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "cvttss2si qnan IM=0",
        "cvttss2si %xmm1,%eax",
        ([0; 2], one(0, QNAN).1),
        0x1122_3344_5566_7788,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "cvttss2si 3e9 IM=0",
        "cvttss2si %xmm1,%eax",
        ([0; 2], one(0, f(3e9)).1),
        0x1122_3344_5566_7788,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "cvtss2si 1.5 PM=0",
        "cvtss2si %xmm1,%eax",
        ([0; 2], one(0, f(1.5)).1),
        0x1122_3344_5566_7788,
        0x0f80,
        true,
        0x0fa0,
        None,
    );
    add(
        "cvtsd2ss 1e300 OM=0",
        "cvtsd2ss %xmm1,%xmm0",
        (one(f(9.0), 0).0, pd([1e300, 1.0])),
        0,
        0x1b80,
        true,
        0x1ba8,
        None,
    );
    add(
        "cvtsd2ss 2^200 OM=0",
        "cvtsd2ss %xmm1,%xmm0",
        (one(f(9.0), 0).0, pd([2f64.powi(200), 1.0])),
        0,
        0x1b80,
        true,
        0x1b88,
        None,
    );
    add(
        "cvtsd2ss 2^-140 UM=0",
        "cvtsd2ss %xmm1,%xmm0",
        (one(f(9.0), 0).0, pd([2f64.powi(-140), 1.0])),
        0,
        0x1780,
        true,
        0x1790,
        None,
    );
    add(
        "cvtsd2ss 2^-140+ UM=0",
        "cvtsd2ss %xmm1,%xmm0",
        (
            one(f(9.0), 0).0,
            pd([f64::from_bits(2f64.powi(-140).to_bits() | 1 << 24), 1.0]),
        ),
        0,
        0x1780,
        true,
        0x17b0,
        None,
    );
    add(
        "cvtsi2ss 0x1000001 PM=0",
        "cvtsi2ss %eax,%xmm0",
        one(f(9.0), 0),
        0x100_0001,
        0x0f80,
        true,
        0x0fa0,
        None,
    );
    add(
        "roundss snan IM=0",
        "roundss $4,%xmm1,%xmm0",
        one(f(9.0), SNAN),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "roundss 1.5 imm4 PM=0",
        "roundss $4,%xmm1,%xmm0",
        one(f(9.0), f(1.5)),
        0,
        0x0f80,
        true,
        0x0fa0,
        None,
    );
    add(
        "divsd 1/mem0 ZM=0",
        "divsd (%rdi),%xmm0",
        (pd([1.0, 7.0]), [0; 2]),
        0,
        0x1d80,
        true,
        0x1d84,
        None,
    );
    add(
        "addss max+3e38 OM=0",
        "addss %xmm1,%xmm0",
        one(0x7f7f_ffff, BIG),
        0,
        0x1b80,
        true,
        0x1ba8,
        None,
    );
    add(
        "addss big+big OM=0 (exact)",
        "addss %xmm1,%xmm0",
        one(BIG, BIG),
        0,
        0x1b80,
        true,
        0x1b88,
        None,
    );
    add(
        "addss 2^24+1 PM=0",
        "addss %xmm1,%xmm0",
        one(f(16777216.0), f(1.0)),
        0,
        0x0f80,
        true,
        0x0fa0,
        None,
    );
    add(
        "divps [1/3,1/0,0/0,8/2] ZM=0",
        "divps %xmm1,%xmm0",
        div4,
        0,
        0x1d80,
        true,
        0x1d85,
        None,
    );
    add(
        "divps [1/3,1/0,0/0,8/2] IM=0",
        "divps %xmm1,%xmm0",
        div4,
        0,
        0x1f00,
        true,
        0x1f05,
        None,
    );
    add(
        "divps [1/3,1/0,0/0,8/2] PM=0",
        "divps %xmm1,%xmm0",
        div4,
        0,
        0x0f80,
        true,
        0x0fa5,
        None,
    );
    add(
        "divps [1/3,1/0,0/0,8/2] masked",
        "divps %xmm1,%xmm0",
        div4,
        0,
        0x1f80,
        false,
        0x1fa5,
        Some(ps([0x3eaa_aaab, 0x7f80_0000, 0xffc0_0000, f(4.0)])),
    );
    add(
        "mulps [ovf,exact,den*1,4] OM=0",
        "mulps %xmm1,%xmm0",
        (
            ps([BIG, f(1.0), DEN, f(2.0)]),
            ps([BIG, f(3.0), f(1.0), f(2.0)]),
        ),
        0,
        0x1b80,
        true,
        0x1baa,
        None,
    );
    add(
        "mulps [ovf,inexact,1,4] PM=0 OM=1",
        "mulps %xmm1,%xmm0",
        (
            ps([BIG, f(1.1), f(1.0), f(2.0)]),
            ps([BIG, f(3.3), f(1.0), f(2.0)]),
        ),
        0,
        0x0f80,
        true,
        0x0fa8,
        None,
    );
    add(
        "mulps [ovf,unf,1,4] UM=0 OM=1",
        "mulps %xmm1,%xmm0",
        (
            ps([BIG, MINN, f(1.0), f(2.0)]),
            ps([BIG, f(0.3), f(1.0), f(2.0)]),
        ),
        0,
        0x1780,
        true,
        0x17b8,
        None,
    );
    add(
        "divps [1/0,den/1,..] DM=0 ZM=1",
        "divps %xmm1,%xmm0",
        (
            ps([f(1.0), DEN, f(1.0), f(2.0)]),
            ps([0, f(1.0), f(1.0), f(2.0)]),
        ),
        0,
        0x1e80,
        true,
        0x1e86,
        None,
    );
    add(
        "divps [1/0,den/1,..] DM=1 ZM=0",
        "divps %xmm1,%xmm0",
        (
            ps([f(1.0), DEN, f(1.0), f(2.0)]),
            ps([0, f(1.0), f(1.0), f(2.0)]),
        ),
        0,
        0x1d80,
        true,
        0x1d86,
        None,
    );
    add(
        "addps [snan+den,den+1,..] IM=0",
        "addps %xmm1,%xmm0",
        (
            ps([SNAN, DEN, f(1.0), f(2.0)]),
            ps([DEN, f(1.0), f(1.0), f(2.0)]),
        ),
        0,
        0x1f00,
        true,
        0x1f03,
        None,
    );
    add(
        "cmpltps [.,qnan,.,snan] IM=0",
        "cmpltps %xmm1,%xmm0",
        (
            ps([f(1.0), QNAN, f(1.0), f(2.0)]),
            ps([f(2.0), f(1.0), f(1.0), SNAN]),
        ),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "cmpeqps [.,qnan,.,.] IM=0",
        "cmpeqps %xmm1,%xmm0",
        (
            ps([f(1.0), QNAN, f(1.0), f(2.0)]),
            ps([f(2.0), f(1.0), f(1.0), f(2.0)]),
        ),
        0,
        0x1f00,
        false,
        0x1f00,
        Some([0, u64::MAX]),
    );
    add(
        "minps [.,qnan,.,.] IM=0",
        "minps %xmm1,%xmm0",
        (
            ps([f(1.0), QNAN, f(1.0), f(2.0)]),
            ps([f(2.0), f(1.0), f(1.0), f(2.0)]),
        ),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "cvtps2dq [qnan,1e10,3.5,4] IM=0",
        "cvtps2dq %xmm1,%xmm0",
        (
            ps([f(1.0), f(2.0), f(3.0), f(4.0)]),
            ps([QNAN, f(1e10), f(3.5), f(4.0)]),
        ),
        0,
        0x1f00,
        true,
        0x1f01,
        None,
    );
    add(
        "mulpd [ovf,inexact] OM=0",
        "mulpd %xmm1,%xmm0",
        (pd([1e200, 1.1]), pd([1e200, 3.3])),
        0,
        0x1b80,
        true,
        0x1ba8,
        None,
    );
    add(
        "rcpps [0,den,..] all unmasked",
        "rcpps %xmm1,%xmm0",
        (
            ps([f(1.0), f(2.0), f(3.0), f(4.0)]),
            ps([0, DEN, f(3.0), f(4.0)]),
        ),
        0,
        0x0000,
        false,
        0x0000,
        None,
    );
    add(
        "dpps ovf OM=0",
        "dpps $0xff,%xmm1,%xmm0",
        (
            ps([BIG, BIG, f(1.0), f(1.0)]),
            ps([BIG, f(1.0), f(1.0), f(1.0)]),
        ),
        0,
        0x1b80,
        true,
        0x1ba8,
        None,
    );
    add(
        "haddps ovf OM=0",
        "haddps %xmm1,%xmm0",
        (ps([BIG, BIG, f(1.0), f(1.0)]), ps([f(1.0); 4])),
        0,
        0x1b80,
        true,
        0x1b88,
        None,
    );
    add(
        "addps clean, ZE preset ZM=0",
        "addps %xmm1,%xmm0",
        (ps([f(1.0); 4]), ps([f(1.0); 4])),
        0,
        0x1d84,
        false,
        0x1d84,
        Some(ps([f(2.0); 4])),
    );
    v
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

/// Every measured SSE case, in the interpreter and through the JIT: the fault is #XM at the
/// instruction with XMM0, RAX and EFLAGS as before it and MXCSR as the CPU left it; a case
/// the CPU did not fault on runs through with the CPU's MXCSR and result.
#[test]
fn sse_cases_match_the_cpu() {
    let _g = setup();
    let mut bad = Vec::new();
    for s in sse_cases() {
        for mode in [Mode::Interp, Mode::Jit] {
            let (fault, mx, x0, rax, fl, rip) = run_sse(&s, mode, Switch::Interp);
            let want = if s.fault {
                (Some(Fault::SimdFp), s.mx_out, s.x0, s.rax, 0x95, 5)
            } else {
                (None, s.mx_out, s.out.unwrap_or(x0), rax, fl, rip)
            };
            if (fault, mx, x0, rax, fl, rip) != want {
                bad.push(format!(
                    "{} ({mode:?}): fault {fault:?} mxcsr {mx:#x} xmm0 {x0:x?} rax {rax:#x} flags {fl:#x} rip+{rip}, a CPU: fault {:?} mxcsr {:#x} xmm0 {:x?}",
                    s.name, want.0, want.1, want.2
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// With the switch off nothing faults, whatever MXCSR masks: the masked response, as before.
#[test]
fn switch_off_never_faults() {
    let _g = setup();
    for s in sse_cases() {
        for mode in [Mode::Interp, Mode::Jit] {
            let (fault, ..) = run_sse(&s, mode, Switch::Off);
            assert_eq!(fault, None, "{} ({mode:?})", s.name);
        }
    }
}
