//! SIMDLOWER without FEAT_FRINTTS (plan 9 (j)): the conversions to integers keep
//! today's code word for word with the switch on. Its own test binary: the feature answer is
//! process-wide (`jit::without_feat_frintts`).

use vmmate_x86::jit::{self, Config, Jit};
use vmmate_x86::testkit;

#[test]
fn without_frintts_the_conversions_are_todays() {
    assert!(!jit::without_feat_frintts());
    let _g = testkit::lock();
    let on = Config {
        simd_lower: true,
        ..Config::default()
    };
    for f in [
        "cvttsd2si %xmm2,%eax",
        "cvtsd2si %xmm2,%rax",
        "cvttss2si %xmm1,%r9d",
        "cvtss2si %xmm1,%rcx",
        "cvtps2dq %xmm3,%xmm4",
        "cvttps2dq %xmm3,%xmm4",
        "cvttpd2dq %xmm6,%xmm7",
        "cvtpd2dq %xmm6,%xmm7",
    ] {
        let one = testkit::assemble(&format!("_p:\n{f}\n_e:\n")).expect("assemble");
        let (mut off, mut lo) = (Jit::new(Config::default()), Jit::new(on));
        let w = jit::codegen_words(&mut [&mut off, &mut lo], one.func("p"));
        assert!(w[0].is_some(), "{f}: not translated");
        assert_eq!(
            w[0], w[1],
            "{f}: the switch changed the code without FRINTTS"
        );
    }
}
