//! SSE4.1's variable blends (PBLENDVB, BLENDVPS, BLENDVPD; implicit mask XMM0) in the
//! interpreter and the JIT, register and memory sources, against values
//! computed from the SDM's operation sections. Some DX11 clients run BLENDVPS without
//! checking CPUID (previously raising an illegal instruction fault on startup).

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, Snap};

/// The reference: lanes of `lane` bytes from `b` where the mask lane's top bit is set.
fn reference(a: [u64; 2], b: [u64; 2], mask: [u64; 2], lane: usize) -> [u64; 2] {
    let bytes = |v: [u64; 2]| {
        let mut o = [0u8; 16];
        o[..8].copy_from_slice(&v[0].to_le_bytes());
        o[8..].copy_from_slice(&v[1].to_le_bytes());
        o
    };
    let (ab, bb, mb) = (bytes(a), bytes(b), bytes(mask));
    let mut o = ab;
    for k in (0..16).step_by(lane) {
        if mb[k + lane - 1] & 0x80 != 0 {
            o[k..k + lane].copy_from_slice(&bb[k..k + lane]);
        }
    }
    [
        u64::from_le_bytes(o[..8].try_into().unwrap()),
        u64::from_le_bytes(o[8..].try_into().unwrap()),
    ]
}

#[test]
fn variable_blends_follow_xmm0() {
    let _g = testkit::lock();
    // xmm1 = blend(xmm1, xmm2); xmm3 = blend(xmm3, [rsi]) for each width
    let forms = [("pblendvb", 1usize), ("blendvps", 4), ("blendvpd", 8)];
    let a: [u64; 2] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
    let b: [u64; 2] = [0x9999_aaaa_bbbb_cccc, 0xdddd_eeee_ffff_0123];
    let masks: [[u64; 2]; 4] = [
        [0x8000_0000_0000_0000, 0x0000_0000_8000_0000],
        [0x0080_0000_8000_0080, 0x8080_8080_0000_0000],
        [0xffff_ffff_ffff_ffff, 0],
        [0x7f7f_7f7f_7f7f_7f7f, 0x7f7f_7f7f_7f7f_7f7f],
    ];
    for (mn, lane) in forms {
        let src = format!(
            "
            .globl _f
            _f:
            {mn} %xmm0, %xmm2, %xmm1
            {mn} %xmm0, (%rsi), %xmm3
        "
        );
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("f");
        let w = testkit::window();
        let mut data = vec![0u8; 64];
        data[..8].copy_from_slice(&b[0].to_le_bytes());
        data[8..16].copy_from_slice(&b[1].to_le_bytes());
        for mask in masks {
            let mut snap = Snap::default();
            snap.gpr[6] = w.data;
            snap.xmm[0] = mask;
            snap.xmm[1] = a;
            snap.xmm[2] = b;
            snap.xmm[3] = a;
            let case = Case {
                name: mn,
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let want = reference(a, b, mask, lane);
            for mode in [Mode::Interp, Mode::Jit] {
                let (out, _) = testkit::run_emulated(&case, mode, Config::default())
                    .unwrap_or_else(|f| panic!("{mn} {mode:?}: {f:?}"));
                assert_eq!(
                    out.xmm[1], want,
                    "{mn} {mode:?} register source, mask {mask:x?}"
                );
                assert_eq!(
                    out.xmm[3], want,
                    "{mn} {mode:?} memory source, mask {mask:x?}"
                );
                assert_eq!(out.xmm[0], mask, "{mn} {mode:?}: XMM0 unchanged");
            }
        }
    }
}
