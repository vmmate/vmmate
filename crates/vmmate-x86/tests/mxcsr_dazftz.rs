//! MXCSR DAZ and FTZ set together (0x9fc0): an LDMXCSR then SSE multiplies whose
//! input is a denormal (flushed under DAZ) and whose result is one (flushed under FTZ), as games
//! set MXCSR; each control alone, and both, under the interpreter and the JIT with the engine's
//! levers and FP switches.

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, Rng};

const ENGINE: &str =
    "every,ic,fault_flags,x87_t1,dispatch2,avxq,statemap,flags2,ywb,shuf1,flagx,shuf2";

fn data(mxcsr: u32) -> Vec<u8> {
    let mut d = vec![0u8; 4096];
    d[0..4].copy_from_slice(&mxcsr.to_le_bytes());
    d[4..8].copy_from_slice(&0x1f80u32.to_le_bytes());
    d[8..16].copy_from_slice(&1e-310f64.to_le_bytes());
    d[16..24].copy_from_slice(&1152921504606846976.0f64.to_le_bytes());
    d[40..48].copy_from_slice(&f64::from_bits(0x0010_0000_0000_0001).to_le_bytes());
    d[48..56].copy_from_slice(&0.5f64.to_le_bytes());
    d
}

#[test]
fn daz_and_ftz_together_flush_inputs_and_outputs() {
    let _g = testkit::lock();
    let src = "_p:\nldmxcsr (%rbx)\nmovsd 8(%rbx),%xmm0\nmulsd 16(%rbx),%xmm0\nmovsd %xmm0,24(%rbx)\n\
               movsd 40(%rbx),%xmm1\nmulsd 48(%rbx),%xmm1\nmovsd %xmm1,56(%rbx)\nstmxcsr 32(%rbx)\n\
               ldmxcsr 4(%rbx)\n_e:\n";
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("p");
    let mut failures = Vec::new();
    for mx in [0x1f80u32, 0x1fc0, 0x9f80, 0x9fc0] {
        let d = data(mx);
        let mut rng = Rng(0x9fc0);
        let snap = testkit::random_snap(&mut rng, d.len() as u64);
        let case = Case {
            name: "dazftz",
            code,
            data: &d,
            snap,
            flag_mask: 0,
        };
        let mut cfgs: Vec<(String, Config)> = vec![("interp".into(), Config::default())];
        for lv in ["", ENGINE] {
            for nf in [false, true] {
                for fx in [vmmate_x86::fpx::Switch::Off, vmmate_x86::fpx::Switch::On] {
                    let mut c = Config::default().with_levers(lv).expect("levers");
                    c.native_fpcr = nf;
                    c.fp_exceptions = fx;
                    cfgs.push((format!("jit {lv:?} native_fpcr {nf} fpx {fx:?}"), c));
                }
            }
        }
        for (name, c) in cfgs {
            let mode = if name == "interp" {
                Mode::Interp
            } else {
                Mode::Jit
            };
            let (_, out) = testkit::run_emulated(&case, mode, c).expect("run");
            let f = |o: usize| f64::from_le_bytes(out[o..o + 8].try_into().unwrap());
            let (din, dout) = (f(24), f(56));
            let (daz, ftz) = (mx & 0x40 != 0, mx & 0x8000 != 0);
            if (din == 0.0) != daz || (dout == 0.0) != ftz {
                failures.push(format!("mxcsr {mx:#x} {name}: in {din:e} out {dout:e}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
