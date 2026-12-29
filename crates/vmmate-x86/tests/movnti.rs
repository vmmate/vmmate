//! MOVNTI (NP 0F C3 /r, SSE2): real programs store with it
//! (2026-10-21; it was #UD, so a program that used it stopped). The
//! non-temporal hint only changes caching, so the result is a plain MOV store's, in the
//! interpreter and the JIT; the register form and 66/F2/F3 prefixes are #UD.

use vmmate_x86::decode::{Op, decode, decode32};
use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{Fault, Mode};

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
    ]
}

#[test]
fn movnti_decodes_as_a_store() {
    // movnti %ecx,(%r8), movnti %r9,0x8(%rdi), 32-bit mode movnti %eax,(%ecx)
    for (b, size, len, bits64) in [
        (&[0x41, 0x0f, 0xc3, 0x08][..], 4, 4, true),
        (&[0x4c, 0x0f, 0xc3, 0x4f, 0x08], 8, 5, true),
        (&[0x0f, 0xc3, 0x01], 4, 3, false),
    ] {
        let i = if bits64 { decode(b, 0) } else { decode32(b, 0) }.unwrap();
        assert_eq!(
            (i.op, i.size, i.len as usize),
            (Op::Mov, size, len),
            "{b:02x?}"
        );
    }
    // register destination, 66/F2/F3 prefixes: #UD
    for b in [
        &[0x0f, 0xc3, 0xc1][..],
        &[0x66, 0x0f, 0xc3, 0x01],
        &[0xf2, 0x0f, 0xc3, 0x01],
        &[0xf3, 0x0f, 0xc3, 0x01],
    ] {
        assert!(decode(b, 0).is_err(), "{b:02x?}");
    }
}

#[test]
fn movnti_stores_like_mov() {
    let _g = testkit::lock();
    let nt = testkit::assemble(
        "movnti %ecx,0x10(%rdi); movnti %r9,0x18(%rdi); movnti %eax,-0x3(%rsi,%rcx,1)",
    )
    .expect("assemble")
    .text;
    let mov =
        testkit::assemble("mov %ecx,0x10(%rdi); mov %r9,0x18(%rdi); mov %eax,-0x3(%rsi,%rcx,1)")
            .expect("assemble")
            .text;
    let mut rng = Rng(7);
    for _ in 0..16 {
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.gpr[1] = rng.below(0x200) + 3; // RCX: an index inside the data
        for (mname, mode, cfg) in modes() {
            let run = |code: &[u8]| {
                testkit::run_emulated(
                    &Case {
                        name: "movnti",
                        code,
                        data: &data,
                        snap,
                        flag_mask: 0,
                    },
                    mode,
                    cfg,
                )
                .map(|(s, d)| (s.gpr, s.rflags, d))
            };
            assert_eq!(run(&nt), run(&mov), "[{mname}]");
        }
    }
}

#[test]
fn movnti_register_form_is_ud() {
    let _g = testkit::lock();
    let code = [0x0f, 0xc3, 0xc1]; // movnti with mod = 11
    let mut rng = Rng(9);
    let data = vec![0u8; 4096];
    let snap = testkit::random_snap(&mut rng, data.len() as u64);
    for (mname, mode, cfg) in modes() {
        let r = testkit::run_emulated(
            &Case {
                name: "movnti-reg",
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            },
            mode,
            cfg,
        );
        assert!(
            matches!(r, Err(Fault::InvalidOpcode)),
            "[{mname}]: {:?}",
            r.map(|_| ())
        );
    }
}
