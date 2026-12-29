//! A
//! loop tier 2 can only partly lower (it stops at MOVSD) formed a region of its first five
//! instructions, so every iteration left the region for tier 1 and came back, with the NZCV
//! carrier saved at each entry and converted at each exit. An x64 region that holds none of the
//! loop's back edges is refused now (TIER2_NO_LOOP), and a loop tier 2 lowers whole still forms
//! its region.

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, tier2_log, tier2_stats};
use vmmate_x86::testkit::{self, Case, Snap};

const LDST: &str = "movaps 256(%rsi),%xmm0; movups 260(%rsi),%xmm1; movaps %xmm0,512(%rsi); \
                    movups %xmm1,532(%rsi); movss 256(%rsi),%xmm2";

fn kernel(body: &str) -> Vec<u8> {
    let src = format!(
        ".text\n_p:\nmov $3000,%edi\n1:\n{}\nsub $1,%edi\njnz 1b\n_e:\n",
        body.replace("; ", "\n")
    );
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn case<'a>(code: &'a [u8], data: &'a [u8]) -> Case<'a> {
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[4] = w.data + 0x8000;
    s.gpr[6] = w.data;
    Case {
        name: "tier2_hot_exit",
        code,
        data,
        snap: s,
        flag_mask: 0x8d5,
    }
}

#[test]
fn a_region_left_every_iteration_after_a_few_instructions_is_refused_on_x64() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let data: Vec<u8> = (0..0x1000u32).map(|i| (i * 7 + 3) as u8).collect();
    let partial = kernel(&format!(
        "{LDST}; movsd 264(%rsi),%xmm3; movlps %xmm3,552(%rsi); {LDST}; movsd 264(%rsi),%xmm3; \
         movlps %xmm3,552(%rsi)"
    ));
    let whole = kernel(&format!("{LDST}; {LDST}"));
    let no_loop = || {
        tier2_log()
            .iter()
            .filter(|l| l.contains(vmmate_x86::jit::TIER2_NO_LOOP))
            .count()
    };
    for (name, code, region) in [("partial", &partial, false), ("whole", &whole, true)] {
        let c = case(code, &data);
        let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
        let before = tier2_stats().regions;
        let before_no_loop = no_loop();
        let got = testkit::run_emulated(&c, Mode::Jit, vmmate_xtajit::x64_config()).expect("jit");
        let after_no_loop = no_loop();
        let d = testkit::diff(&want, &got, 0x8d5);
        assert!(d.is_empty(), "{name}: {d}");
        assert_eq!(
            tier2_stats().regions > before,
            region,
            "{name}: region formed {} (want {region})\n{:#?}",
            tier2_stats().regions > before,
            tier2_log()
        );
        if name == "partial" {
            assert!(
                after_no_loop > before_no_loop,
                "{name}: expected {} (before {before_no_loop}, after {after_no_loop})\n{:#?}",
                vmmate_x86::jit::TIER2_NO_LOOP,
                tier2_log()
            );
        }
    }
}
