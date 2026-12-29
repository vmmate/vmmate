//! MXCSR DAZ+FTZ (0x9fc0) on a thread in Apple's x86-64 compatibility mode
//! (hardware TSO), where FPCR.FZ is accepted but inert on M2: the JIT probes FZ on that thread
//! (`jit::probe_fp_host`) and must flush exactly as the interpreter does, each control alone
//! and both. Without the cross-architecture entitlement (cargo test) the thread cannot enter
//! the mode, so FZ-inert code generation is forced on a plain thread; the engine-side check is
//! fundprobe `fpmode 9fc0` under tso Hardware.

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
    d[16..24].copy_from_slice(&1_152_921_504_606_846_976.0f64.to_le_bytes());
    d[40..48].copy_from_slice(&f64::from_bits(0x0010_0000_0000_0001).to_le_bytes());
    d[48..56].copy_from_slice(&0.5f64.to_le_bytes());
    d
}

fn failures(code: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for mx in [0x1f80u32, 0x1fc0, 0x9f80, 0x9fc0] {
        let d = data(mx);
        let mut rng = Rng(0x9fc0);
        let snap = testkit::random_snap(&mut rng, d.len() as u64);
        let case = Case {
            name: "dazftz-compat",
            code,
            data: &d,
            snap,
            flag_mask: 0,
        };
        for lv in ["", ENGINE] {
            for nf in [false, true] {
                for fx in [vmmate_x86::fpx::Switch::Off, vmmate_x86::fpx::Switch::On] {
                    let mut c = Config::default().with_levers(lv).expect("levers");
                    c.native_fpcr = nf;
                    c.fp_exceptions = fx;
                    let (_, o) = testkit::run_emulated(&case, Mode::Jit, c).expect("run");
                    let f = |i: usize| f64::from_le_bytes(o[i..i + 8].try_into().unwrap());
                    let (din, dout) = (f(24), f(56));
                    let (daz, ftz) = (mx & 0x40 != 0, mx & 0x8000 != 0);
                    if (din == 0.0) != daz || (dout == 0.0) != ftz {
                        out.push(format!(
                            "mxcsr {mx:#x} jit {lv:?} native_fpcr {nf} fpx {fx:?}: in {din:e} out {dout:e}"
                        ));
                    }
                }
            }
        }
    }
    out
}

#[test]
fn daz_and_ftz_under_compat_mode() {
    let _g = testkit::lock();
    let src = "_p:\nldmxcsr (%rbx)\nmovsd 8(%rbx),%xmm0\nmulsd 16(%rbx),%xmm0\nmovsd %xmm0,24(%rbx)\n\
               movsd 40(%rbx),%xmm1\nmulsd 48(%rbx),%xmm1\nmovsd %xmm1,56(%rbx)\nstmxcsr 32(%rbx)\n\
               ldmxcsr 4(%rbx)\n_e:\n";
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("p").to_vec();
    // in compatibility mode: the probe decides; elsewhere (no entitlement, as under cargo test)
    // FZ-inert code generation is forced, which must be exact on any thread
    let (compat, inert, fixed) = std::thread::spawn(move || {
        let compat = vmmate_x86::jit::enable_hw_tso();
        let inert = if compat {
            vmmate_x86::jit::probe_fp_host().0
        } else {
            vmmate_x86::jit::set_fz_inert(true);
            true
        };
        let fixed = failures(&code);
        vmmate_x86::jit::set_fz_inert(false);
        (compat, inert, fixed)
    })
    .join()
    .expect("thread");
    eprintln!("compatibility mode {compat}, fpcr.fz inert {inert}");
    assert!(fixed.is_empty(), "{}", fixed.join("\n"));
}
