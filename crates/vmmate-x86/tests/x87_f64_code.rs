//! With `Config::x87_f64` off (its default) the translator emits the code it emitted before
//! the switch existed (docs/designs/x86-x87-f64.md): x87 blocks' code, the words that depend on
//! where things are placed zeroed, hashed under the default, the x87 levers' and xtajit's
//! all-on configuration. Uses only what the base had before the switch, except the
//! `test_translate_words` hook (mod.rs, added by this lane; copy it into a base first), so the
//! same file runs on both trees: `X87_F64_CODE_HASHES=<file>` writes the hashes when the file
//! does not exist and compares with it when it does.

use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit;

const BODIES: &[&str] = &[
    "flds 0(%rbx); fmuls 4(%rbx); flds 8(%rbx); fmuls 12(%rbx); faddp; fadds 24(%rbx); fstps 0x200(%rbx)",
    "fldl 0x40(%rbx); fmull 0x48(%rbx); faddl 0x50(%rbx); fmull 0x48(%rbx); faddl 0x58(%rbx); fstpl 0x200(%rbx)",
    "fldl 0x40(%rbx); fldl 0x48(%rbx); fdivr %st(1), %st; fsqrt; fmul %st(1), %st; fstpl 0x200(%rbx); fstpl 0x208(%rbx)",
    "fldl 0x40(%rbx); fldl 0x48(%rbx); fld %st(1); fmul %st(1), %st; fxch %st(2); fsubr %st(1), %st; fchs; fabs; fcom %st(1); fstp %st(2); fcompl 0x50(%rbx); fnstsw %ax; fstpl 0x200(%rbx); fstpl 0x208(%rbx)",
    "filds 0xd0(%rbx); fildl 0xc0(%rbx); fmulp; fiaddl 0xc4(%rbx); fidivs 0xd2(%rbx); fstps 0x200(%rbx)",
    "fld1; fldz; faddl 0x40(%rbx); fmul %st(1), %st; fld1; fdivrp; fsubp; fstpl 0x200(%rbx)",
    "fldl 0x40(%rbx); fsin; fldl 0x48(%rbx); fprem; fstpl 0x200(%rbx); fstpl 0x208(%rbx)",
];

#[test]
fn x87_f64_off_code() {
    let _g = testkit::lock();
    let w = testkit::window();
    let t1 = Config {
        x87_carry: true,
        x87_pe_sticky: true,
        x87_vcache: true,
        x87_screen_run: true,
        ..Config::default()
    };
    // (xtajit's defaults: the x87 levers, every control-transfer lever, the all-on set)
    let allon = Config {
        native_fpcr: true,
        ec_ret_slot: true,
        fault_flags: true,
        split_lock_exact: true,
        fp_exceptions: vmmate_x86::fpx::Switch::On,
        ..t1.with_levers("every").expect("every")
    };
    let mut got = String::new();
    for body in BODIES {
        let src = format!(
            "_p:\nfldcw 0x3f0(%rbx)\n{}\n_e:\n",
            body.replace("; ", "\n")
        );
        let code = testkit::assemble(&src)
            .expect("assemble")
            .func("p")
            .to_vec();
        for cfg in [Config::default(), t1, allon] {
            // SAFETY: the window's code region, under the lock.
            unsafe {
                let c = std::slice::from_raw_parts_mut(w.code as *mut u8, code.len() + 16);
                c.fill(0xcc);
                c[..code.len()].copy_from_slice(&code);
            }
            let mut j = jit::Jit::new(cfg);
            let words = jit::test_translate_words(&mut j, w.code).expect("translates");
            let h = words.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
                (h ^ x as u64).wrapping_mul(0x100_0000_01b3)
            });
            got += &format!("{h:016x} {}\n", words.len());
        }
    }
    eprint!("x87_f64_off_code:\n{got}");
    let Ok(path) = std::env::var("X87_F64_CODE_HASHES") else {
        return;
    };
    match std::fs::read_to_string(&path) {
        Ok(want) => assert_eq!(
            got, want,
            "the code with the switch off differs from {path}'s"
        ),
        Err(_) => std::fs::write(&path, &got).expect("write the hashes"),
    }
}
