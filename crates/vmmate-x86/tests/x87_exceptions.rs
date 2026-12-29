//! Unmasked x87 exceptions (#MF; audit D4) with `Config::fp_exceptions` on: the unmasked
//! responses, the delivery at the next waiting instruction, FIP, FDP and FOP, the save images and
//! the context conversions. The expected values are a CPU's: hw-mf.c and its output
//! hw-mf-amd-epyc.txt (an AMD EPYC), whose case bodies these
//! are, byte for byte, with the same data layout (the hw-mf.c `struct io`).
//!
//! Every case runs in the interpreter. Through the JIT a case runs where generated code can
//! already reach the delivery point today: FWAIT and the helper-run instructions (FLDENV,
//! FRSTOR, FXSAVE, FNSTENV) test for a pending exception, the x87 fast paths, FLDCW, EMMS and
//! the MMX forms do not leave generated code after an interpreter helper raised one (the
//! run-loop exits of the D4 JIT half); those cases are marked `interp_only`.
//!
//! Known deviations, not tested: FNSTCW shows control word bit 6 as stored (a CPU reads it as
//! 1: 0x1332 reads back 0x1372); FIP, FDP and FOP are recorded only when an instruction raises
//! an unmasked exception (a CPU records them at every non-control instruction); the images'
//! FDS is Windows' data selector 0x2B (Linux shows 0) and their reserved upper halves are zero
//! (a CPU writes ones).
//!
//! ```text
//! export CARGO_TARGET_DIR=target/pregate-x86 \
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-Ctarget-cpu=apple-m1 -Ctarget-feature=-sb,-ssbs,-frintts'
//! cargo test -p vmmate-x86 --target aarch64-unknown-linux-gnu --test x87_exceptions --no-run
//! cd crates/vmmate-x86 && qemu-aarch64 -cpu neoverse-v1,sve=off -L /usr/aarch64-linux-gnu \
//!   ../../target/pregate-x86/aarch64-unknown-linux-gnu/debug/deps/x87_exceptions-<hash>
//! ```

use vmmate_x86::btcpu::{self, AMD64_CONTEXT_SIZE, I386_CONTEXT_SIZE, ctx32};
use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Fault, Mode, x87};

/// hw-mf.c's prologue before each body (its `_at` label follows it).
const PROLOGUE: &str = "fninit; xor %eax,%eax; xor %ecx,%ecx; cmp $1,%ecx";
const LD: &str = "fldcw 32(%rdi)";
/// The data block: hw-mf.c's `struct io` offsets.
const OUT: usize = 16;
const ENV: usize = 48;
const FX: usize = 192;
const XS: usize = 1024;

fn asm(body: &str) -> Vec<u8> {
    let src = format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .unwrap_or_else(|e| panic!("assemble: {e}\n{src}"))
        .func("p")
        .to_vec()
}

/// An address the CPU reported: relative to the body or the data block, or absolute, or the
/// low 32 bits of a body or data address (a pointer that went through a 32-bit image).
/// `Earlier`: an FDP an earlier instruction set (the CPU keeps the last memory operand's; the
/// emulator records pointers only at the raising instruction, a known deviation): not compared.
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    Body(u64),
    Data(u64),
    Abs(u64),
    Body32(u64),
    Data32(u64),
    Earlier,
}

impl At {
    fn value(self, body: u64, data: u64, got: u64) -> u64 {
        match self {
            At::Body(n) => body + n,
            At::Data(n) => data + n,
            At::Abs(v) => v,
            At::Body32(n) => (body + n) & 0xffff_ffff,
            At::Data32(n) => (data + n) & 0xffff_ffff,
            At::Earlier => got,
        }
    }
}

/// One case of hw-mf-amd-epyc.txt: the body after the prologue, the data block, and the CPU's state
/// at the trap (or after the body when nothing trapped).
#[derive(Clone)]
struct Mf {
    name: &'static str,
    body: String,
    data: Vec<u8>,
    rax: u64,
    /// The trap's offset in the body; None: no trap.
    at: Option<u64>,
    cw: u16,
    sw: u16,
    ftw: u8,
    /// ST(0), ST(1), ... (compared while valid).
    st: Vec<u128>,
    /// FOP, FIP, FDP.
    ptr: Option<(u16, At, At)>,
    ax: Option<u16>,
    fl: Option<u64>,
    /// The bytes at OUT afterwards.
    out: Option<Vec<u8>>,
    interp_only: bool,
}

fn c(name: &'static str, body: &str, cw: u16) -> Mf {
    let mut data = vec![0u8; 4096];
    data[OUT..OUT + 16].fill(0xcc);
    data[32..34].copy_from_slice(&cw.to_le_bytes());
    Mf {
        name,
        body: body.to_string(),
        data,
        rax: 0,
        at: None,
        cw: 0,
        sw: 0,
        ftw: 0,
        st: Vec::new(),
        ptr: None,
        ax: None,
        fl: Some(0x95),
        out: None,
        interp_only: false,
    }
}

impl Mf {
    fn d(mut self, v: f64) -> Self {
        self.data[40..48].copy_from_slice(&v.to_le_bytes());
        self
    }
    fn f32b(mut self, b: u32) -> Self {
        self.data[40..44].copy_from_slice(&b.to_le_bytes());
        self
    }
    fn t80(mut self, m: u64, se: u16) -> Self {
        self.data[0..8].copy_from_slice(&m.to_le_bytes());
        self.data[8..10].copy_from_slice(&se.to_le_bytes());
        self
    }
    fn cw2(mut self, v: u16) -> Self {
        self.data[34..36].copy_from_slice(&v.to_le_bytes());
        self
    }
    /// hw-mf.c's ENV(): a 28-byte environment at ENV (registers empty).
    fn env(mut self, cw: u16, sw: u16, tw: u16) -> Self {
        self.data[ENV..ENV + 112].fill(0);
        self.data[ENV..ENV + 2].copy_from_slice(&cw.to_le_bytes());
        self.data[ENV + 4..ENV + 6].copy_from_slice(&sw.to_le_bytes());
        self.data[ENV + 8..ENV + 10].copy_from_slice(&tw.to_le_bytes());
        self
    }
    /// hw-mf.c's FX(): an FXSAVE image at FX.
    fn fx(mut self, cw: u16, sw: u16, ftw: u8) -> Self {
        self.data[FX..FX + 512].fill(0);
        self.data[FX..FX + 2].copy_from_slice(&cw.to_le_bytes());
        self.data[FX + 2..FX + 4].copy_from_slice(&sw.to_le_bytes());
        self.data[FX + 4] = ftw;
        self.data[FX + 24..FX + 28].copy_from_slice(&0x1f80u32.to_le_bytes());
        self.data[FX + 28..FX + 32].copy_from_slice(&0xffffu32.to_le_bytes());
        self
    }
    fn trap(mut self, at: u64, cw: u16, sw: u16, ftw: u8, st: &[u128]) -> Self {
        self.at = Some(at);
        (self.cw, self.sw, self.ftw, self.st) = (cw, sw, ftw, st.to_vec());
        self
    }
    fn after(mut self, cw: u16, sw: u16, ftw: u8, st: &[u128]) -> Self {
        self.at = None;
        (self.cw, self.sw, self.ftw, self.st) = (cw, sw, ftw, st.to_vec());
        self
    }
    fn ptr(mut self, fop: u16, fip: At, fdp: At) -> Self {
        self.ptr = Some((fop, fip, fdp));
        self
    }
    fn ax(mut self, v: u16) -> Self {
        self.ax = Some(v);
        self
    }
    fn fl(mut self, v: u64) -> Self {
        self.fl = Some(v);
        self
    }
    fn out(mut self, bytes: &[u8]) -> Self {
        self.out = Some(bytes.to_vec());
        self
    }
    fn interp_only(mut self) -> Self {
        self.interp_only = true;
        self
    }
}

const ONE: u128 = 0x3fff_8000_0000_0000_0000;
const INDEF: u128 = 0xffff_c000_0000_0000_0000;
const QNAN80: u128 = 0x7fff_c000_0000_0000_0000;
const CC4: [u8; 4] = [0xcc; 4];
const CC8: [u8; 8] = [0xcc; 8];

fn ld(s: &str) -> String {
    format!("{LD}; {s}")
}

/// The cases of hw-mf-amd-epyc.txt, in its order.
fn cases() -> Vec<Mf> {
    let qnan = f64::NAN;
    let big = (1u64 << 63, 0x7ffe);
    let minn = (1u64 << 63, 0x0001);
    let zdiv = "fld1; fdivl 40(%rdi)";
    vec![
        // control word 0x1332: IM, ZM, OM unmasked, PC 64
        c(
            "cw1332 zero-divide",
            &ld(&format!("{zdiv}; nop; fwait")),
            0x1332,
        )
        .d(0.0)
        .trap(9, 0x1372, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40)),
        c("cw1332 invalid", &ld("fldz; fdivl 40(%rdi); fwait"), 0x1332)
            .d(0.0)
            .trap(8, 0x1372, 0xb881, 0x80, &[0])
            .ptr(0x477, At::Body(5), At::Data(40)),
        c(
            "cw1332 overflow to a register",
            &ld("fldt 0(%rdi); fld %st(0); fmulp %st,%st(1); fwait"),
            0x1332,
        )
        .t80(big.0, big.1)
        .trap(9, 0x1372, 0xb888, 0x80, &[0x5ffd_8000_0000_0000_0000])
        .ptr(0x6c9, At::Body(7), At::Earlier),
        c(
            "cw1332 overflow to m32",
            &ld("fldl 40(%rdi); fstps 16(%rdi); fwait"),
            0x1332,
        )
        .d(1e300)
        .trap(9, 0x1372, 0xb888, 0x80, &[0x43e3_bf21_e440_03ac_e000])
        .ptr(0x15f, At::Body(6), At::Data(16))
        .out(&CC4),
        c(
            "cw1332 fistpl 1e30",
            &ld("fldl 40(%rdi); fistpl 16(%rdi); fwait"),
            0x1332,
        )
        .d(1e30)
        .trap(9, 0x1372, 0xb881, 0x80, &[0x4062_c9f2_c9cd_0467_5000])
        .ptr(0x35f, At::Body(6), At::Data(16))
        .out(&CC4),
        c(
            "cw1332 1/3 (PE masked)",
            &ld("fld1; fdivl 40(%rdi); fwait"),
            0x1332,
        )
        .d(3.0)
        .after(0x1372, 0x3a20, 0x80, &[0x3ffd_aaaa_aaaa_aaaa_aaab]),
        // each class, register and memory destinations
        c(
            "faddp 2^16383 OM=0",
            &ld("fldt 0(%rdi); fld %st(0); faddp %st,%st(1); fwait"),
            0x377,
        )
        .t80(big.0, big.1)
        .trap(9, 0x377, 0xb888, 0x80, &[0x1fff_8000_0000_0000_0000])
        .ptr(0x6c1, At::Body(7), At::Earlier),
        c(
            "fmulp 1.5*2^16383 OM=0",
            &ld("fldt 0(%rdi); fld %st(0); fmulp %st,%st(1); fwait"),
            0x377,
        )
        .t80(0xc000_0000_0000_0000, 0x7ffe)
        .trap(9, 0x377, 0xb888, 0x80, &[0x5ffe_9000_0000_0000_0000])
        .ptr(0x6c9, At::Body(7), At::Earlier),
        c(
            "fmulp (1.5+u)*2^16383 OM=0 PM=0",
            &ld("fldt 0(%rdi); fld %st(0); fmulp %st,%st(1); fwait"),
            0x357,
        )
        .t80(0xc000_0000_0000_0001, 0x7ffe)
        .trap(9, 0x357, 0xbaa8, 0x80, &[0x5ffe_9000_0000_0000_0002])
        .ptr(0x6c9, At::Body(7), At::Earlier),
        c(
            "fsts 1e300 (no pop) OM=0",
            &ld("fldl 40(%rdi); fsts 16(%rdi); fwait"),
            0x377,
        )
        .d(1e300)
        .trap(9, 0x377, 0xb888, 0x80, &[0x43e3_bf21_e440_03ac_e000])
        .ptr(0x157, At::Body(6), At::Data(16))
        .out(&CC4),
        c(
            "fstpl 2^16383 OM=0",
            &ld("fldt 0(%rdi); fstpl 16(%rdi); fwait"),
            0x377,
        )
        .t80(big.0, big.1)
        .trap(8, 0x377, 0xb888, 0x80, &[0x7ffe_8000_0000_0000_0000])
        .ptr(0x55f, At::Body(5), At::Data(16))
        .out(&CC8),
        c(
            "fists 1e5 IM=0",
            &ld("fldl 40(%rdi); fists 16(%rdi); fwait"),
            0x37e,
        )
        .d(1e5)
        .trap(9, 0x37e, 0xb881, 0x80, &[0x400f_c350_0000_0000_0000])
        .ptr(0x757, At::Body(6), At::Data(16))
        .out(&[0xcc, 0xcc]),
        c(
            "fistpll 2.5 PM=0",
            &ld("fldl 40(%rdi); fistpll 16(%rdi); fwait"),
            0x35f,
        )
        .d(2.5)
        .trap(9, 0x35f, 0x80a0, 0, &[])
        .ptr(0x77f, At::Body(6), At::Data(16))
        .out(&[2, 0, 0, 0, 0, 0, 0, 0]),
        c(
            "fbstp 1e19 IM=0",
            &ld("fldl 40(%rdi); fbstp 16(%rdi); fwait"),
            0x37e,
        )
        .d(1e19)
        .trap(9, 0x37e, 0xb881, 0x80, &[0x403e_8ac7_2304_89e8_0000])
        .ptr(0x777, At::Body(6), At::Data(16))
        .out(&CC8),
        c(
            "fstps 1/3 PM=0",
            &ld("fldl 40(%rdi); fstps 16(%rdi); fwait"),
            0x35f,
        )
        .d(1.0 / 3.0)
        .trap(9, 0x35f, 0x82a0, 0, &[])
        .ptr(0x15f, At::Body(6), At::Data(16))
        .out(&0x3eaa_aaabu32.to_le_bytes()),
        c(
            "fsts m32 of an empty ST(0) IM=0",
            &ld("fsts 16(%rdi); fwait"),
            0x37e,
        )
        .trap(6, 0x37e, 0x80c1, 0, &[])
        .ptr(0x157, At::Body(3), At::Data(16))
        .out(&CC4),
        c(
            "fadd st(1) empty IM=0",
            &ld("fld1; fadd %st(1),%st; fwait"),
            0x37e,
        )
        .trap(7, 0x37e, 0xb8c1, 0x80, &[ONE])
        .ptr(0x0c1, At::Body(5), At::Abs(0)),
        c(
            "stack overflow IM=0",
            &ld("fld1; fld1; fld1; fld1; fld1; fld1; fld1; fld1; fldz; fwait"),
            0x37e,
        )
        .trap(21, 0x37e, 0x82c1, 0xff, &[ONE, ONE, ONE])
        .ptr(0x1ee, At::Body(19), At::Abs(0)),
        c(
            "stack overflow masked",
            &ld("fld1; fld1; fld1; fld1; fld1; fld1; fld1; fld1; fldz; fwait"),
            0x37f,
        )
        .after(0x37f, 0x3a41, 0xff, &[INDEF, ONE]),
        c(
            "fcom qnan IM=0",
            &ld("fldl 40(%rdi); fld1; fcom %st(1); fnstsw %ax; fwait"),
            0x37e,
        )
        .d(qnan)
        .trap(12, 0x37e, 0xf581, 0xc0, &[ONE, QNAN80])
        .ptr(0x0d1, At::Body(8), At::Earlier)
        .ax(0xf581),
        c(
            "fcom qnan masked",
            &ld("fldl 40(%rdi); fld1; fcom %st(1); fnstsw %ax; fwait"),
            0x37f,
        )
        .d(qnan)
        .after(0x37f, 0x7501, 0xc0, &[ONE, QNAN80])
        .ax(0x7501),
        c(
            "fucom qnan IM=0",
            &ld("fldl 40(%rdi); fld1; fucom %st(1); fnstsw %ax; fwait"),
            0x37e,
        )
        .d(qnan)
        .after(0x37e, 0x7500, 0xc0, &[ONE, QNAN80])
        .ax(0x7500),
        c(
            "fcomi qnan IM=0",
            &ld("fldl 40(%rdi); fld1; fcomi %st(1),%st; fnstsw %ax; fwait"),
            0x37e,
        )
        .d(qnan)
        .trap(12, 0x37e, 0xb081, 0xc0, &[ONE, QNAN80])
        .ptr(0x3f1, At::Body(8), At::Earlier)
        .ax(0xb081)
        .fl(0x45),
        c(
            "fcomi qnan masked",
            &ld("fldl 40(%rdi); fld1; fcomi %st(1),%st; fnstsw %ax; fwait"),
            0x37f,
        )
        .d(qnan)
        .after(0x37f, 0x3001, 0xc0, &[ONE, QNAN80])
        .ax(0x3001)
        .fl(0x45),
        c(
            "fcompp qnan IM=0",
            &ld("fldl 40(%rdi); fld1; fcompp; fnstsw %ax; fwait"),
            0x37e,
        )
        .d(qnan)
        .trap(12, 0x37e, 0xf581, 0xc0, &[ONE, QNAN80])
        .ptr(0x6d9, At::Body(8), At::Earlier)
        .ax(0xf581),
        c(
            "fmulp 2^-16382 squared UM=0",
            &ld("fldt 0(%rdi); fld %st(0); fmulp %st,%st(1); fwait"),
            0x36f,
        )
        .t80(minn.0, minn.1)
        .trap(9, 0x36f, 0xb890, 0x80, &[0x2003_8000_0000_0000_0000])
        .ptr(0x6c9, At::Body(7), At::Earlier),
        c(
            "fmulp 2^-16382 squared masked",
            &ld("fldt 0(%rdi); fld %st(0); fmulp %st,%st(1); fwait"),
            0x37f,
        )
        .t80(minn.0, minn.1)
        .after(0x37f, 0x3830, 0x80, &[0]),
        c(
            "fmulp (1.5+u)*2^-16382 squared UM=0 PM=0",
            &ld("fldt 0(%rdi); fld %st(0); fmulp %st,%st(1); fwait"),
            0x34f,
        )
        .t80(0xc000_0000_0000_0001, 0x0001)
        .trap(9, 0x34f, 0xbab0, 0x80, &[0x2004_9000_0000_0000_0002])
        .ptr(0x6c9, At::Body(7), At::Earlier),
        c(
            "fstps 1e-40 UM=0",
            &ld("fldl 40(%rdi); fstps 16(%rdi); fwait"),
            0x36f,
        )
        .d(1e-40)
        .trap(9, 0x36f, 0xb890, 0x80, &[0x3f7a_8b61_313b_babc_e000])
        .ptr(0x15f, At::Body(6), At::Data(16))
        .out(&CC4),
        c(
            "fstps 2^-130 (exact) UM=0",
            &ld("fldl 40(%rdi); fstps 16(%rdi); fwait"),
            0x36f,
        )
        .d(2f64.powi(-130))
        .trap(9, 0x36f, 0xb890, 0x80, &[0x3f7d_8000_0000_0000_0000])
        .ptr(0x15f, At::Body(6), At::Data(16))
        .out(&CC4)
        .interp_only(),
        c(
            "flds denormal DM=0 (loads)",
            &ld("flds 40(%rdi); fwait"),
            0x37d,
        )
        .f32b(1)
        .trap(6, 0x37d, 0xb882, 0x80, &[0x3f6a_8000_0000_0000_0000])
        .ptr(0x147, At::Body(3), At::Data(40)),
        c(
            "fadds denormal DM=0",
            &ld("fld1; fadds 40(%rdi); fwait"),
            0x37d,
        )
        .f32b(1)
        .trap(8, 0x37d, 0xb882, 0x80, &[ONE])
        .ptr(0x047, At::Body(5), At::Data(40)),
        c("fsqrt -1 IM=0", &ld("fld1; fchs; fsqrt; fwait"), 0x37e)
            .trap(9, 0x37e, 0xb881, 0x80, &[0xbfff_8000_0000_0000_0000])
            .ptr(0x1fa, At::Body(7), At::Abs(0)),
        c("fxtract 0 ZM=0", &ld("fldz; fxtract; fwait"), 0x37b)
            .trap(7, 0x37b, 0xb884, 0x80, &[0])
            .ptr(0x1f4, At::Body(5), At::Abs(0)),
        c(
            "fscale 2^20000 OM=0",
            &ld("fldl 40(%rdi); fld1; fscale; fwait"),
            0x377,
        )
        .d(20000.0)
        .trap(
            10,
            0x377,
            0xb088,
            0xc0,
            &[0x2e1f_8000_0000_0000_0000, 0x400d_9c40_0000_0000_0000],
        )
        .ptr(0x1fd, At::Body(8), At::Earlier),
        // delivery points (ZM=0: fld1; fdivl 0 raises at +5)
        c(
            "next x87 instruction",
            &ld(&format!("{zdiv}; nop; fld1; nop")),
            0x37b,
        )
        .trap(9, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40))
        .interp_only(),
        c(
            "fxch",
            &ld(&format!("{zdiv}; nop; fxch %st(1); nop")),
            0x37b,
        )
        .trap(9, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40))
        .interp_only(),
        c(
            "fnstsw, fnstcw, fxsave64 do not wait",
            &ld(&format!(
                "{zdiv}; fnstsw %ax; fnstcw 16(%rdi); fxsave64 192(%rdi); nop; fwait"
            )),
            0x37b,
        )
        .trap(22, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40))
        .ax(0xb884),
        c("fnclex", &ld(&format!("{zdiv}; fnclex; fwait")), 0x37b).after(
            0x37b,
            0x3800,
            0x80,
            &[ONE],
        ),
        c("fninit", &ld(&format!("{zdiv}; fninit; fwait")), 0x37b).after(0x37f, 0, 0, &[]),
        c("emms", &ld(&format!("{zdiv}; nop; emms; nop")), 0x37b)
            .trap(9, 0x37b, 0xb884, 0x80, &[ONE])
            .interp_only(),
        c(
            "movq mm0,mm1",
            &ld(&format!("{zdiv}; nop; movq %mm0,%mm1; nop")),
            0x37b,
        )
        .trap(9, 0x37b, 0xb884, 0x80, &[ONE])
        .interp_only(),
        c(
            "movd eax,mm1",
            &ld(&format!("{zdiv}; nop; movd %eax,%mm1; nop")),
            0x37b,
        )
        .trap(9, 0x37b, 0xb884, 0x80, &[ONE])
        .interp_only(),
        c(
            "cvtpi2ps m64 does not wait",
            &ld(&format!("{zdiv}; nop; cvtpi2ps 16(%rdi),%xmm1; nop; fwait")),
            0x37b,
        )
        .trap(14, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40)),
        // save images (checked by save_images_match_the_cpu)
        c(
            "fnstenv",
            &ld(&format!("{zdiv}; fnstenv 48(%rdi); fnstsw %ax; nop; fwait")),
            0x37b,
        )
        .after(0x37f, 0x3804, 0x80, &[ONE])
        .ax(0x3804),
        c(
            "fnsave",
            &ld(&format!("{zdiv}; fnsave 48(%rdi); nop; fwait")),
            0x37b,
        )
        .after(0x37f, 0, 0, &[]),
        c(
            "fxsave",
            &ld(&format!("{zdiv}; fxsave 192(%rdi); nop; fwait")),
            0x37b,
        )
        .trap(16, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40)),
        c(
            "fxsave64",
            &ld(&format!("{zdiv}; fxsave64 192(%rdi); nop; fwait")),
            0x37b,
        )
        .trap(17, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40)),
        c(
            "data16 fnstenv",
            &ld(&format!("{zdiv}; data16 fnstenv 48(%rdi); nop; fninit")),
            0x37b,
        )
        .after(0x37f, 0, 0, &[]),
        // mask changes
        c(
            "fldcw waits: a pending exception is taken at it",
            &ld(&format!("{zdiv}; nop; fldcw 34(%rdi); nop; fwait")),
            0x37b,
        )
        .cw2(0x37f)
        .trap(9, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40))
        .interp_only(),
        c(
            "fldcw unmasking a set flag",
            &ld(&format!(
                "{zdiv}; nop; fldcw 34(%rdi); nop; fnstsw %ax; fwait"
            )),
            0x37f,
        )
        .cw2(0x37b)
        .trap(15, 0x37b, 0xb884, 0x80, &[0x7fff_8000_0000_0000_0000])
        .ax(0xb884)
        .interp_only(),
        c(
            "fnstenv masks, fldenv restores",
            &ld(&format!(
                "{zdiv}; fnstenv 48(%rdi); nop; fldenv 48(%rdi); nop; fnstsw %ax; fwait"
            )),
            0x37b,
        )
        .trap(18, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body32(5), At::Data32(40))
        .ax(0xb884),
        c(
            "fldenv cw 37b sw 0004",
            "fldenv 48(%rdi); nop; fnstsw %ax; nop; fwait",
            0x37f,
        )
        .env(0x37b, 0x0004, 0xffff)
        .trap(7, 0x37b, 0x8084, 0, &[])
        .ptr(0, At::Abs(0), At::Abs(0))
        .ax(0x8084),
        c(
            "fldenv cw 37f sw 8080",
            "fldenv 48(%rdi); nop; fnstsw %ax; nop; fwait",
            0x37f,
        )
        .env(0x37f, 0x8080, 0xffff)
        .after(0x37f, 0, 0, &[])
        .ax(0),
        c(
            "fldenv cw 37b sw 8084",
            "fldenv 48(%rdi); nop; fnstsw %ax; nop; fwait",
            0x37f,
        )
        .env(0x37b, 0x8084, 0xffff)
        .trap(7, 0x37b, 0x8084, 0, &[])
        .ax(0x8084),
        c(
            "frstor cw 37b sw 0004",
            "frstor 48(%rdi); nop; fnstsw %ax; nop; fwait",
            0x37f,
        )
        .env(0x37b, 0x0004, 0xffff)
        .trap(7, 0x37b, 0x8084, 0, &[])
        .ptr(0, At::Abs(0), At::Abs(0))
        .ax(0x8084),
        c(
            "fxrstor64 cw 37b sw 0004",
            "fxrstor64 192(%rdi); nop; fnstsw %ax; nop; fwait",
            0x37f,
        )
        .fx(0x37b, 0x0004, 0)
        .trap(12, 0x37b, 0x8084, 0, &[])
        .ptr(0, At::Abs(0), At::Abs(0))
        .ax(0x8084),
        c(
            "fxrstor64 cw 37f sw 8080",
            "fxrstor64 192(%rdi); nop; fnstsw %ax; nop; fwait",
            0x37f,
        )
        .fx(0x37f, 0x8080, 0)
        .after(0x37f, 0, 0, &[])
        .ax(0),
        c(
            "fldenv waits",
            &ld(&format!(
                "{zdiv}; nop; fldenv 48(%rdi); nop; fnstsw %ax; fwait"
            )),
            0x37b,
        )
        .env(0x37f, 0, 0xffff)
        .trap(9, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40)),
        c(
            "frstor waits",
            &ld(&format!(
                "{zdiv}; nop; frstor 48(%rdi); nop; fnstsw %ax; fwait"
            )),
            0x37b,
        )
        .env(0x37f, 0, 0xffff)
        .trap(9, 0x37b, 0xb884, 0x80, &[ONE])
        .ptr(0x477, At::Body(5), At::Data(40)),
        c(
            "fxrstor64 does not wait",
            &ld(&format!(
                "{zdiv}; nop; fxrstor64 192(%rdi); nop; fnstsw %ax; fwait"
            )),
            0x37b,
        )
        .fx(0x37f, 0, 0)
        .after(0x37f, 0, 0, &[]),
        c(
            "handler: fninit; fwait; fldcw",
            &ld(&format!(
                "{zdiv}; nop; fninit; fwait; fldcw 32(%rdi); fld1; fwait"
            )),
            0x37b,
        )
        .after(0x37b, 0x3800, 0x80, &[ONE]),
    ]
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

fn cfg(switch: Switch) -> Config {
    Config {
        fp_exceptions: switch,
        ..Config::default()
    }
}

/// What a run left: the fault, the state, the data block, and the body's and data's addresses.
struct Ran {
    fault: Option<Fault>,
    c: CpuState,
    data: Vec<u8>,
    body: u64,
    dat: u64,
}

fn run(m: &Mf, mode: Mode, switch: Switch) -> Ran {
    let pro = asm(PROLOGUE).len() as u64;
    let code = asm(&format!("{PROLOGUE}; {}; nop", m.body));
    let mut snap = Snap {
        gpr: [0; 16],
        rflags: 0x202,
        mxcsr: 0x1f80,
        xmm: [[0; 2]; 16],
    };
    snap.gpr[0] = m.rax;
    snap.gpr[7] = testkit::window().data;
    let case = Case {
        name: m.name,
        code: &code,
        data: &m.data,
        snap,
        flag_mask: 0x8d5,
    };
    let r = testkit::run_emulated(&case, mode, cfg(switch));
    let w = testkit::window();
    // SAFETY: the data window is mapped for the life of the process and holds the run's data
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, m.data.len()) }.to_vec();
    Ran {
        fault: r.err(),
        c: testkit::last_state(),
        data,
        body: w.code + pro,
        dat: w.data,
    }
}

/// The differences between a run and the CPU's values.
fn check(m: &Mf, r: &Ran) -> Vec<String> {
    let mut bad = Vec::new();
    let c = &r.c;
    let want_fault = m.at.map(|_| Fault::X87Fp);
    if r.fault != want_fault {
        bad.push(format!("fault {:?}, a CPU {want_fault:?}", r.fault));
        return bad;
    }
    if let Some(at) = m.at
        && c.rip != r.body + at
    {
        bad.push(format!(
            "trap at +{}, a CPU +{at}",
            c.rip.wrapping_sub(r.body)
        ));
    }
    let img = x87::fxsave_image(c, 16);
    let (cw, sw, ftw) = (
        c.x87_cw_sw as u16 | 0x40,
        (c.x87_cw_sw >> 16) as u16,
        img[4],
    );
    if (cw, sw, ftw) != (m.cw, m.sw, m.ftw) {
        bad.push(format!(
            "cw {cw:04x} sw {sw:04x} ftw {ftw:02x}, a CPU {:04x} {:04x} {:02x}",
            m.cw, m.sw, m.ftw
        ));
    }
    let top = (sw >> 11) & 7;
    for (i, want) in m.st.iter().enumerate() {
        if ftw >> ((top as usize + i) & 7) & 1 == 0 {
            bad.push(format!("st{i} empty, a CPU {want:020x}"));
            continue;
        }
        let mut b = [0u8; 16];
        b[..10].copy_from_slice(&img[32 + 16 * i..42 + 16 * i]);
        let got = u128::from_le_bytes(b);
        if got != *want {
            bad.push(format!("st{i} {got:020x}, a CPU {want:020x}"));
        }
    }
    if let Some((fop, fip, fdp)) = m.ptr {
        let want = (
            fop,
            fip.value(r.body, r.dat, c.x87_fip),
            fdp.value(r.body, r.dat, c.x87_fdp),
        );
        if (c.x87_fop, c.x87_fip, c.x87_fdp) != want {
            bad.push(format!(
                "fop {:03x} fip {:#x} fdp {:#x}, a CPU {:03x} {:#x} {:#x}",
                c.x87_fop, c.x87_fip, c.x87_fdp, want.0, want.1, want.2
            ));
        }
    }
    if let Some(ax) = m.ax
        && c.gpr[0] as u16 != ax
    {
        bad.push(format!("ax {:04x}, a CPU {ax:04x}", c.gpr[0] as u16));
    }
    if let Some(fl) = m.fl
        && c.rflags() & 0x8d5 != fl
    {
        bad.push(format!("flags {:#x}, a CPU {fl:#x}", c.rflags() & 0x8d5));
    }
    if let Some(out) = &m.out
        && r.data[OUT..OUT + out.len()] != out[..]
    {
        bad.push(format!(
            "memory {:02x?}, a CPU {out:02x?}",
            &r.data[OUT..OUT + out.len()]
        ));
    }
    bad
}

/// Every measured case in the interpreter, and through the JIT where generated code reaches
/// the delivery point today (see the module doc).
#[test]
fn x87_cases_match_the_cpu() {
    let _g = setup();
    let mut bad = Vec::new();
    let mut n = 0;
    for m in cases() {
        for mode in [Mode::Interp, Mode::Jit] {
            if mode == Mode::Jit && m.interp_only {
                continue;
            }
            n += 1;
            let r = run(&m, mode, Switch::Interp);
            for b in check(&m, &r) {
                bad.push(format!("{} ({mode:?}): {b}", m.name));
            }
        }
    }
    assert!(n > 100, "{n} runs");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// With the switch off nothing is delivered and FWAIT does nothing: every case runs to its
/// end, and FIP, FDP and FOP stay zero.
#[test]
fn switch_off_never_delivers() {
    let _g = setup();
    for m in cases() {
        for mode in [Mode::Interp, Mode::Jit] {
            let r = run(&m, mode, Switch::Off);
            assert_eq!(r.fault, None, "{} ({mode:?})", m.name);
            assert_eq!(
                (r.c.x87_fip, r.c.x87_fdp, r.c.x87_fop),
                (0, 0, 0),
                "{} ({mode:?})",
                m.name
            );
        }
    }
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn case(name: &str) -> Mf {
    cases().into_iter().find(|m| m.name == name).unwrap()
}

/// The images FNSTENV, FNSAVE, FXSAVE (32-bit form), FXSAVE64 and the 16-bit FNSTENV store after
/// the raise, as hw-mf-amd-epyc.txt shows them (FDS and the reserved halves excepted: the module
/// doc), in the interpreter and through the JIT.
#[test]
fn save_images_match_the_cpu() {
    let _g = setup();
    let mut bad = Vec::new();
    for mode in [Mode::Interp, Mode::Jit] {
        for name in ["fnstenv", "fnsave"] {
            let r = run(&case(name), mode, Switch::Interp);
            let e = &r.data[ENV..];
            let got = (
                u16_at(e, 0),
                u16_at(e, 4),
                u16_at(e, 8),
                u32_at(e, 12),
                u32_at(e, 16),
                u32_at(e, 20),
            );
            let want = (
                0x37b,
                0xb884,
                0x3fff,
                (r.body + 5) as u32,
                0x0477_0033,
                (r.dat + 40) as u32,
            );
            if got != want {
                bad.push(format!("{name} ({mode:?}): {got:x?}, a CPU {want:x?}"));
            }
        }
        let r = run(&case("fxsave"), mode, Switch::Interp);
        let f = &r.data[FX..];
        let got = (
            u16_at(f, 0),
            u16_at(f, 2),
            f[4],
            u16_at(f, 6),
            u32_at(f, 8),
            u32_at(f, 12),
            u32_at(f, 16),
        );
        let want = (
            0x37b,
            0xb884,
            0x80,
            0x477,
            (r.body + 5) as u32,
            0x33,
            (r.dat + 40) as u32,
        );
        if got != want {
            bad.push(format!("fxsave ({mode:?}): {got:x?}, a CPU {want:x?}"));
        }
        for name in ["fxsave64", "fnstsw, fnstcw, fxsave64 do not wait"] {
            let r = run(&case(name), mode, Switch::Interp);
            let f = &r.data[FX..];
            let got = (
                u16_at(f, 0),
                u16_at(f, 2),
                f[4],
                u16_at(f, 6),
                u64_at(f, 8),
                u64_at(f, 16),
            );
            let want = (0x37b, 0xb884, 0x80, 0x477, r.body + 5, r.dat + 40);
            if got != want {
                bad.push(format!("{name} ({mode:?}): {got:x?}, a CPU {want:x?}"));
            }
        }
        let r = run(&case("data16 fnstenv"), mode, Switch::Interp);
        let e = &r.data[ENV..];
        let got = (
            u16_at(e, 0),
            u16_at(e, 2),
            u16_at(e, 4),
            u16_at(e, 6),
            u16_at(e, 8),
            u16_at(e, 10),
        );
        let want = (
            0x37b,
            0xb884,
            0x3fff,
            (r.body + 5) as u16,
            0x33,
            (r.dat + 40) as u16,
        );
        if got != want {
            bad.push(format!(
                "data16 fnstenv ({mode:?}): {got:x?}, a CPU {want:x?}"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// XSAVE64 stores FOP, FIP and FDP as FXSAVE64 does, and XRSTOR64 of an image with a pending
/// exception makes the next FWAIT deliver it (the legacy region is FXSAVE's; XRSTOR does not
/// wait, as FXRSTOR, measured).
#[test]
fn xsave_and_xrstor_carry_the_pointers_and_the_pending_exception() {
    let _g = setup();
    let body = format!(
        "{LD}; fld1; fdivl 40(%rdi); mov $3,%eax; xor %edx,%edx; xsave64 {XS}(%rdi); fninit; xrstor64 {XS}(%rdi); nop; fwait"
    );
    let m = c("xsave64; fninit; xrstor64; fwait", &body, 0x37b);
    for mode in [Mode::Interp, Mode::Jit] {
        let r = run(&m, mode, Switch::Interp);
        let x = &r.data[XS..];
        let at = r.c.rip.wrapping_sub(r.body);
        let img = (
            u16_at(x, 0),
            u16_at(x, 2),
            u16_at(x, 6),
            u64_at(x, 8),
            u64_at(x, 16),
        );
        assert_eq!(r.fault, Some(Fault::X87Fp), "{mode:?}");
        assert_eq!(
            asm(&body).len() as u64 - 1,
            at,
            "{mode:?}: trap at the FWAIT"
        );
        assert_eq!(
            img,
            (0x37b, 0xb884, 0x477, r.body + 5, r.dat + 40),
            "{mode:?}"
        );
        assert_eq!(
            (r.c.x87_cw_sw, r.c.x87_fip, r.c.x87_fop),
            (0xb884_037b, r.body + 5, 0x477),
            "{mode:?}"
        );
    }
}

/// A state with an exception pending and FIP, FDP and FOP recorded.
fn pending_state(bits32: bool) -> CpuState {
    let mut c = CpuState::new();
    c.fpx = Switch::Interp as u8;
    c.bits32 = bits32 as u64;
    c.x87_cw_sw = 0xb884_037b;
    c.x87.top = 7;
    c.x87.tags = 0x80;
    c.x87.st[7] = 1.0;
    c.x87_fip = if bits32 { 0x40_1005 } else { 0x1_4000_1005 };
    c.x87_fdp = if bits32 { 0x40_2028 } else { 0x1_4000_2028 };
    c.x87_fop = 0x477;
    c
}

/// The i386 context carries FIP, FDP and FOP in FloatSave (ErrorOffset, ErrorSelector with
/// the opcode, DataOffset) and ExtendedRegisters, and loading it restores them and ES.
#[test]
fn i386_context_carries_the_pointers() {
    let c = pending_state(true);
    let mut ctx = [0u8; I386_CONTEXT_SIZE];
    btcpu::context_to_i386(&c, &mut ctx);
    let fs = ctx32::FLOAT_SAVE;
    assert_eq!(
        (
            u32_at(&ctx, fs + 4) as u16,
            u32_at(&ctx, fs + 12),
            u32_at(&ctx, fs + 16),
            u32_at(&ctx, fs + 20)
        ),
        (0xb884, 0x40_1005, 0x0477_0023, 0x40_2028)
    );
    let x = ctx32::EXTENDED;
    assert_eq!(
        (
            u16_at(&ctx, x + 6),
            u32_at(&ctx, x + 8),
            u16_at(&ctx, x + 12),
            u32_at(&ctx, x + 16)
        ),
        (0x477, 0x40_1005, 0x23, 0x40_2028)
    );
    for flags in [ctx32::ALL, ctx32::CONTROL | ctx32::FLOATING_POINT] {
        ctx[0..4].copy_from_slice(&flags.to_le_bytes());
        let mut d = CpuState::new();
        d.fpx = Switch::Interp as u8;
        d.bits32 = 1;
        btcpu::context_from_i386(&mut d, &ctx);
        assert_eq!(
            (d.x87_cw_sw, d.x87_fip, d.x87_fdp, d.x87_fop),
            (0xb884_037b, 0x40_1005, 0x40_2028, 0x477),
            "{flags:#x}"
        );
    }
    let mut masked = ctx;
    masked[fs..fs + 2].copy_from_slice(&0x37fu16.to_le_bytes());
    masked[x..x + 2].copy_from_slice(&0x37fu16.to_le_bytes());
    let mut d = CpuState::new();
    d.fpx = Switch::Interp as u8;
    d.bits32 = 1;
    btcpu::context_from_i386(&mut d, &masked);
    assert_eq!(d.x87_cw_sw, 0x3804_037f, "ES and B follow the loaded masks");
}

/// The x64 context's FltSave is the FXSAVE64 image with the switch on (control, status and
/// tag words, FOP, FIP, FDP) and is read back with CONTEXT_FLOATING_POINT; with the switch
/// off neither direction touches the x87 state, as before.
#[test]
fn amd64_context_carries_the_x87_state() {
    const FLT: usize = 0x100;
    const FLAGS: usize = 0x30;
    let c = pending_state(false);
    let mut ctx = [0xaau8; AMD64_CONTEXT_SIZE];
    btcpu::context_to_amd64(&c, &mut ctx);
    assert_eq!(
        (
            u16_at(&ctx, FLT),
            u16_at(&ctx, FLT + 2),
            ctx[FLT + 4],
            u16_at(&ctx, FLT + 6),
            u64_at(&ctx, FLT + 8),
            u64_at(&ctx, FLT + 16)
        ),
        (0x37b, 0xb884, 0x80, 0x477, 0x1_4000_1005, 0x1_4000_2028)
    );
    let mut d = CpuState::new();
    d.fpx = Switch::Interp as u8;
    btcpu::context_from_amd64(&mut d, &ctx);
    assert_eq!(
        (
            d.x87_cw_sw,
            d.x87.top,
            d.x87.tags,
            d.x87.st[7],
            d.x87_fip,
            d.x87_fdp,
            d.x87_fop
        ),
        (
            0xb884_037b,
            7,
            0x80,
            1.0,
            0x1_4000_1005,
            0x1_4000_2028,
            0x477
        )
    );
    // without CONTEXT_FLOATING_POINT the x87 state stays
    let mut no_fp = ctx;
    no_fp[FLAGS..FLAGS + 4].copy_from_slice(&(0x0010_0000u32 | 0x1 | 0x2).to_le_bytes());
    let mut e = CpuState::new();
    e.fpx = Switch::Interp as u8;
    btcpu::context_from_amd64(&mut e, &no_fp);
    assert_eq!((e.x87_cw_sw, e.x87_fip), (CpuState::new().x87_cw_sw, 0));
    // switch off: FltSave's x87 part untouched, and not read
    let mut off = pending_state(false);
    off.fpx = 0;
    let mut ctx2 = [0xaau8; AMD64_CONTEXT_SIZE];
    btcpu::context_to_amd64(&off, &mut ctx2);
    assert_eq!(ctx2[FLT..FLT + 24], [0xaa; 24]);
    let mut f = CpuState::new();
    btcpu::context_from_amd64(&mut f, &ctx);
    assert_eq!((f.x87_cw_sw, f.x87_fip), (CpuState::new().x87_cw_sw, 0));
}
