//! OPT-REPSTR REPBULK and OPT-NANACC2 under the engine's own configuration (x64_config: every
//! switch the engine reads from its environment, so both together with every other default-on
//! lever), and that set with REPBULK on: REP MOVS / STOS across pages, overlapping, backward,
//! and a deferred NaN run whose NaN comes from its second checked operation, against the
//! interpreter.

use vmmate_x86::Mode;
use vmmate_x86::testkit::{self, Case, Rng};

#[test]
fn engine_config_rep_strings_and_nan_runs() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let engine = vmmate_xtajit::x64_config();
    assert!(engine.nan_acc2, "the engine turns NANACC2 on");
    // (REPBULK's default flip: the engine's own set, and
    // that set with REPBULK on)
    let cfgs = [
        engine,
        vmmate_x86::jit::Config {
            rep_bulk: true,
            ..engine
        },
    ];
    let kernels = [
        (
            "movsb across a page",
            "lea 64(%rbx),%rsi\nlea 3600(%rbx),%rdi\nmov $1000,%ecx\nrep movsb\n",
        ),
        (
            "stosl",
            "lea 7(%rbx),%rdi\nmov $0x5a5a1234,%eax\nmov $1100,%ecx\nrep stosl\n",
        ),
        (
            "movsq backward",
            "std\nlea 6000(%rbx),%rsi\nlea 6100(%rbx),%rdi\nmov $300,%ecx\nrep movsq\ncld\n",
        ),
        (
            "movsb overlapping",
            "lea 100(%rbx),%rsi\nlea 108(%rbx),%rdi\nmov $3000,%ecx\nrep movsb\n",
        ),
        (
            "movsw short",
            "lea 33(%rbx),%rsi\nlea 4000(%rbx),%rdi\nmov $13,%ecx\nrep movsw\n",
        ),
        (
            "nan run",
            "movups 7000(%rbx),%xmm1\nxorps %xmm2,%xmm2\nmovaps %xmm2,%xmm3\naddps %xmm2,%xmm3\n\
             movaps %xmm1,%xmm4\nmulps %xmm2,%xmm4\naddps %xmm3,%xmm4\nmovaps %xmm1,%xmm5\n\
             subps %xmm1,%xmm5\nmovups %xmm3,7100(%rbx)\nmovups %xmm4,7116(%rbx)\n\
             movups %xmm5,7132(%rbx)\n",
        ),
    ];
    let mut bad = Vec::new();
    for (name, body) in kernels {
        let obj = testkit::assemble(&format!("_p:\n{body}_e:\n")).expect("assemble");
        for seed in 0..3u64 {
            let mut rng = Rng(0x7265_7073 + seed);
            let mut d: Vec<u8> = (0..8192).map(|_| rng.u64() as u8).collect();
            // xmm1's source: inf in every lane (inf * 0 and inf - inf make NaNs)
            for k in 0..4 {
                d[7000 + 4 * k..7004 + 4 * k].copy_from_slice(&0x7f80_0000u32.to_le_bytes());
            }
            let snap = testkit::random_snap(&mut rng, d.len() as u64);
            let case = Case {
                name,
                code: obj.func("p"),
                data: &d,
                snap,
                flag_mask: 0,
            };
            let (mut ws, wd) =
                testkit::run_emulated(&case, Mode::Interp, Default::default()).expect("interp");
            // (MXCSR's bits only: the snapshot's upper word carries the run's own marks)
            ws.mxcsr &= 0xffff_ffff;
            for cfg in cfgs {
                let (mut gs, gd) = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit");
                gs.mxcsr &= 0xffff_ffff;
                if (ws, &wd) != (gs, &gd) {
                    let regs: Vec<usize> = (0..16).filter(|&r| ws.gpr[r] != gs.gpr[r]).collect();
                    let xmm: Vec<usize> = (0..16).filter(|&r| ws.xmm[r] != gs.xmm[r]).collect();
                    let bytes = (0..wd.len()).filter(|&k| wd[k] != gd[k]).count();
                    bad.push(format!(
                        "{name} seed {seed} repbulk {}: gpr {regs:?} xmm {xmm:?} rflags {:#x}/{:#x} mxcsr {:#x}/{:#x} bytes {bytes}",
                        cfg.rep_bulk, ws.rflags, gs.rflags, ws.mxcsr, gs.mxcsr
                    ));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
