//! DAZ/FTZ under the engine's own configuration (x64_config: every switch the engine
//! reads from its environment), the probe's sequence: LDMXCSR 0x9fc0, a denormal input and a
//! denormal result.

use vmmate_x86::Mode;
use vmmate_x86::testkit::{self, Case, Rng};

#[test]
fn engine_config_daz_ftz() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "_p:\nldmxcsr (%rbx)\nmovsd 8(%rbx),%xmm0\nmulsd 16(%rbx),%xmm0\nmovsd %xmm0,24(%rbx)\n\
               movsd 40(%rbx),%xmm1\nmulsd 48(%rbx),%xmm1\nmovsd %xmm1,56(%rbx)\nstmxcsr 32(%rbx)\n\
               ldmxcsr 4(%rbx)\n_e:\n";
    let obj = testkit::assemble(src).expect("assemble");
    let mut bad = Vec::new();
    for mx in [0x1f80u32, 0x1fc0, 0x9f80, 0x9fc0] {
        let mut d = vec![0u8; 4096];
        d[0..4].copy_from_slice(&mx.to_le_bytes());
        d[4..8].copy_from_slice(&0x1f80u32.to_le_bytes());
        d[8..16].copy_from_slice(&1e-310f64.to_le_bytes());
        d[16..24].copy_from_slice(&1152921504606846976.0f64.to_le_bytes());
        d[40..48].copy_from_slice(&f64::from_bits(0x0010_0000_0000_0001).to_le_bytes());
        d[48..56].copy_from_slice(&0.5f64.to_le_bytes());
        let snap = testkit::random_snap(&mut Rng(1), d.len() as u64);
        let case = Case {
            name: "dazftz",
            code: obj.func("p"),
            data: &d,
            snap,
            flag_mask: 0,
        };
        let (_, out) =
            testkit::run_emulated(&case, Mode::Jit, vmmate_xtajit::x64_config()).expect("run");
        let f = |o: usize| f64::from_le_bytes(out[o..o + 8].try_into().unwrap());
        let (din, dout) = (f(24), f(56));
        eprintln!(
            "mxcsr {mx:#x}: in {din:e} out {dout:e} stmxcsr {:#x}",
            u32::from_le_bytes(out[32..36].try_into().unwrap())
        );
        if (din == 0.0) != (mx & 0x40 != 0) || (dout == 0.0) != (mx & 0x8000 != 0) {
            bad.push(mx);
        }
    }
    assert!(bad.is_empty(), "{bad:x?}");
}
