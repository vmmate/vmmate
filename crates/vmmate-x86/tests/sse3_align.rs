//! Legacy SSE3/SSSE3 forms with an m128 source raise #GP when it is not 16-byte aligned (SDM
//! exception class 4), in the interpreter and in the JIT alike (emu-perf review: the
//! interpreter checked none of them, the JIT PSHUFB's and PALIGNR's only); LDDQU, MOVDDUP's
//! m64, the VEX forms and SSE4.2's PCMPxSTRx need no alignment.

use vmmate_x86::jit::Config;
use vmmate_x86::state::reg;
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

const ALIGNED: &[&str] = &[
    "haddps (%rsi),%xmm1",
    "haddpd (%rsi),%xmm1",
    "hsubps (%rsi),%xmm1",
    "hsubpd (%rsi),%xmm1",
    "addsubps (%rsi),%xmm1",
    "addsubpd (%rsi),%xmm1",
    "movsldup (%rsi),%xmm1",
    "movshdup (%rsi),%xmm1",
    "psignb (%rsi),%xmm1",
    "psignw (%rsi),%xmm1",
    "psignd (%rsi),%xmm1",
    "pshufb (%rsi),%xmm1",
    "palignr $3,(%rsi),%xmm1",
    "phaddw (%rsi),%xmm1",
    "phsubd (%rsi),%xmm1",
    "pabsb (%rsi),%xmm1",
    "pmulhrsw (%rsi),%xmm1",
    "pmaddubsw (%rsi),%xmm1",
];

const UNALIGNED_OK: &[&str] = &[
    "lddqu (%rsi),%xmm1",
    "movddup (%rsi),%xmm1",
    "vhaddps (%rsi),%xmm1,%xmm1",
    "vpsignw (%rsi),%xmm1,%xmm1",
    "vpshufb (%rsi),%xmm1,%xmm1",
    // SSE4.2 string compares never require alignment (translated and helper forms)
    "pcmpistri $0x00,(%rsi),%xmm1",
    "pcmpistri $0x0c,(%rsi),%xmm1",
    "pcmpestri $0x00,(%rsi),%xmm1",
    "pcmpistrm $0x40,(%rsi),%xmm1",
];

fn run(form: &str, misalign: u64, mode: Mode) -> Result<(), Fault> {
    let code = testkit::assemble(form).expect("assemble").text;
    let data = vec![0u8; 0x1000];
    let w = testkit::window();
    let mut snap = Snap::default();
    snap.gpr[reg::RSI] = w.data + 0x100 + misalign;
    snap.gpr[reg::RSP] = w.data + 0xe00;
    snap.rflags = 0x202;
    snap.mxcsr = 0x1f80;
    let case = Case {
        name: form,
        code: &code,
        data: &data,
        snap,
        flag_mask: 0,
    };
    testkit::run_emulated(&case, mode, Config::default()).map(|_| ())
}

#[test]
fn sse3_ssse3_m128_alignment() {
    let _g = testkit::lock();
    for mode in [Mode::Interp, Mode::Jit] {
        for f in ALIGNED {
            assert_eq!(run(f, 0, mode), Ok(()), "{f} aligned [{mode:?}]");
            for k in [1, 8] {
                assert_eq!(
                    run(f, k, mode),
                    Err(Fault::GeneralProtection),
                    "{f} at +{k} [{mode:?}]"
                );
            }
        }
        for f in UNALIGNED_OK {
            assert_eq!(run(f, 1, mode), Ok(()), "{f} at +1 [{mode:?}]");
        }
    }
}

/// VLDMXCSR raises #GP for reserved MXCSR bits in the JIT too, which translates it as LDMXCSR
/// (the VEX interpreter faults; emu-next delta review).
#[test]
fn vldmxcsr_reserved_bits() {
    let _g = testkit::lock();
    for mode in [Mode::Interp, Mode::Jit] {
        assert_eq!(
            run("movl $0x11f80,(%rsi); vldmxcsr (%rsi)", 0, mode),
            Err(Fault::GeneralProtection),
            "[{mode:?}]"
        );
        assert_eq!(
            run("movl $0x1f80,(%rsi); vldmxcsr (%rsi)", 0, mode),
            Ok(()),
            "[{mode:?}]"
        );
    }
}
