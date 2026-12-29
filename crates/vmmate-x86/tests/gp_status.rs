//! #GP's Windows status: only an instruction user mode may not execute is
//! STATUS_PRIVILEGED_INSTRUCTION; any other #GP, such as a misaligned MOVAPS, is an access
//! violation (vmmate-xtajit maps it with decode::gp_is_privileged). The emulator raises
//! Fault::GeneralProtection for a misaligned MOVAPS in the interpreter and the JIT alike.

use vmmate_x86::decode::gp_is_privileged;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{Fault, Mode};

#[test]
fn privileged_instructions_are_told_from_other_gp_faults() {
    let privileged: &[&[u8]] = &[
        &[0xf4],
        &[0xfa],
        &[0xfb],
        &[0xe4, 0x60],
        &[0xec],
        &[0xee],
        &[0x6c],
        &[0x0f, 0x30],
        &[0x0f, 0x32],
        &[0x0f, 0x09],
        // MOV to/from CR and DR, CLTS, INVD
        &[0x0f, 0x20, 0xc0],
        &[0x0f, 0x22, 0xc0],
        &[0x0f, 0x21, 0xc0],
        &[0x0f, 0x23, 0xc0],
        &[0x0f, 0x06],
        &[0x0f, 0x08],
        // prefixed forms: OUT DX,AX; REP INSB; CS HLT
        &[0x66, 0xee],
        &[0xf3, 0x6c],
        &[0x2e, 0xf4],
    ];
    let other: &[&[u8]] = &[
        &[0x0f, 0x28, 0x06],
        &[0x66, 0x0f, 0x6f, 0x06],
        &[0x0f, 0x29, 0x06],
        &[0x48, 0x0f, 0xc7, 0x0e],
        &[0x0f, 0xae, 0x16],
        &[0x90],
    ];
    for m32 in [false, true] {
        for b in privileged {
            assert!(gp_is_privileged(b, m32), "{b:02x?} m32 {m32}");
        }
        for b in other {
            if m32 && b[0] == 0x48 {
                continue;
            }
            assert!(!gp_is_privileged(b, m32), "{b:02x?} m32 {m32}");
        }
        // an instruction cut short by the end of the readable bytes (a decode at a page's last
        // byte) is not privileged, and never panics
        for b in [&[0x0f][..], &[0x66], &[0x2e], &[0x0f, 0x01], &[0x0f, 0x20]] {
            assert!(!gp_is_privileged(b, m32), "{b:02x?} m32 {m32}");
        }
    }
    // SWAPGS is privileged in 64-bit code; 0f 01 f8 is no SWAPGS in 32-bit code
    assert!(gp_is_privileged(&[0x0f, 0x01, 0xf8], false));
    assert!(!gp_is_privileged(&[0x0f, 0x01, 0xf8], true));
}

#[test]
fn misaligned_movaps_raises_gp_in_both_modes() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let obj = testkit::assemble("_p:\nmovaps 8(%rsi),%xmm0\n_e:\n").expect("assemble");
    let data = vec![0u8; 4096];
    let mut rng = Rng(0x0c00_0005);
    let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
    snap.gpr[vmmate_x86::state::reg::RSI] &= !15;
    let case = Case {
        name: "movaps",
        code: obj.func("p"),
        data: &data,
        snap,
        flag_mask: 0,
    };
    for mode in [Mode::Interp, Mode::Jit] {
        assert_eq!(
            testkit::run_emulated(&case, mode, Config::default()).err(),
            Some(Fault::GeneralProtection),
            "{mode:?}"
        );
    }
}
