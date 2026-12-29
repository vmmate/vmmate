//! OPT-X64 MADDKEEP (Config::maddubs_keep): a VPMADDUBSW right after one with the same
//! register multiplier reuses its sign-extended even and odd bytes and the 0x00ff mask. The
//! interpreter equivalence runs in xcodegen.rs (kernel "madd"); this checks the words.

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit;

const ENGINE: &str = "every,ic,fault_flags,x87_t1,dispatch2,avxq,shuf1,flagx";

fn cfg(levers: &str, on: bool) -> Config {
    let mut c = Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"));
    c.maddubs_keep = on;
    c
}

fn words(body: &str, c: Config) -> usize {
    let src = format!(".text\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    let code = testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec();
    let w = testkit::window();
    // SAFETY: the window is mapped read/write for the process; held under testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(&code);
    jit::block_words(c, w.code).expect("translate").len()
}

#[test]
fn adjacent_maddubs_reuse_the_multiplier() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    // (body, words saved): 256 after 256 (both halves' three words and the mask); 256 after
    // 128 or 128 after 256 (the low half's and the mask); three in a row; a destination that
    // is the multiplier, a rewritten multiplier, a memory multiplier and an instruction
    // between keep nothing
    let cases = [
        (
            "vpmaddubsw %ymm7,%ymm0,%ymm1; vpmaddubsw %ymm7,%ymm2,%ymm3; ret",
            7,
        ),
        (
            "vpmaddubsw %xmm7,%xmm0,%xmm1; vpmaddubsw %ymm7,%ymm2,%ymm3; ret",
            4,
        ),
        (
            "vpmaddubsw %ymm7,%ymm0,%ymm1; vpmaddubsw %xmm7,%xmm2,%xmm3; ret",
            4,
        ),
        (
            "vpmaddubsw %ymm7,%ymm0,%ymm1; vpmaddubsw %ymm7,%ymm2,%ymm3; \
             vpmaddubsw %ymm7,%ymm4,%ymm5; ret",
            14,
        ),
        (
            "vpmaddubsw %ymm7,%ymm0,%ymm7; vpmaddubsw %ymm7,%ymm2,%ymm3; ret",
            0,
        ),
        (
            "vpmaddubsw %ymm7,%ymm0,%ymm1; vpxor %ymm0,%ymm7,%ymm7; \
             vpmaddubsw %ymm7,%ymm2,%ymm3; ret",
            0,
        ),
        (
            "vpmaddubsw (%rsi),%ymm0,%ymm1; vpmaddubsw (%rsi),%ymm2,%ymm3; ret",
            0,
        ),
        (
            "vpmaddubsw %ymm7,%ymm0,%ymm1; vpaddw %ymm1,%ymm1,%ymm1; \
             vpmaddubsw %ymm7,%ymm2,%ymm3; ret",
            0,
        ),
        // (a branch lands on the second: a join)
        (
            "test %eax,%eax; jz 2f; vpmaddubsw %ymm7,%ymm0,%ymm1; \
             2: vpmaddubsw %ymm7,%ymm2,%ymm3; ret",
            0,
        ),
    ];
    for (body, saved) in cases {
        let off = words(body, cfg(ENGINE, false));
        let on = words(body, cfg(ENGINE, true));
        assert_eq!(off - on, saved, "{body}: {off} words off, {on} on");
        // (without SHUF1's join list nothing is kept)
        let mut nj = cfg(ENGINE, true);
        nj.shuf_single = false;
        let nj_off = Config {
            maddubs_keep: false,
            ..nj
        };
        assert_eq!(
            words(body, nj),
            words(body, nj_off),
            "{body}: kept without shuf1"
        );
        // Under Config::vra, dynamic evictable MbKeep saves the same words on adjacent register
        // multipliers (with 1-inst lookahead) and never keeps for memory/non-adjacent/join cases.
        let mut vra_off = cfg(ENGINE, false);
        vra_off.vra = true;
        let mut vra_on = cfg(ENGINE, true);
        vra_on.vra = true;
        let voff = words(body, vra_off);
        let von = words(body, vra_on);
        if saved > 0 {
            assert!(
                von < voff,
                "{body}: vra+maddkeep did not save words ({voff} off vs {von} on)"
            );
        } else {
            assert_eq!(
                von, voff,
                "{body}: vra+maddkeep changed words on non-kept case ({voff} off vs {von} on)"
            );
        }
    }
}

fn equiv_case<'a>(code: &'a [u8], data: &'a [u8]) -> testkit::Case<'a> {
    let w = testkit::window();
    let mut s = testkit::Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..testkit::Snap::default()
    };
    for (k, v) in s.gpr.iter_mut().enumerate() {
        *v = 0x0101_0101_0101_0101u64.wrapping_mul(k as u64 + 3);
    }
    s.gpr[4] = w.data + 0xff0;
    s.gpr[5] = w.data;
    testkit::Case {
        name: "maddkeep",
        code,
        data,
        snap: s,
        flag_mask: 0x8d5,
    }
}

/// `pre`, then `body` in a loop of 37 (ECX), then every YMM register stored at 0xc00 (the
/// snapshot holds no upper half), under the interpreter and under the JIT (no levers, AVXQ
/// with SHUF1, the engine's; the switch off and on): the same registers, flags and memory.
fn matches_the_interpreter(pre: &str, body: &str, on: fn(&mut Config)) {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let ystore: String = (0..16)
        .map(|k| format!("vmovdqu %ymm{k},{:#x}(%rbp)\n", 0xc00 + 32 * k))
        .collect();
    let src = format!(
        ".text\n_p:\n{}\nmov $37,%ecx\n1:\n{}\ndec %ecx\njnz 1b\n{ystore}_e:\n",
        pre.replace("; ", "\n"),
        body.replace("; ", "\n")
    );
    let code = testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec();
    let data: Vec<u8> = (0..0x1000u32).map(|k| (k * 13 + 7) as u8).collect();
    let c = equiv_case(&code, &data);
    let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
    let engine_vra = format!("{ENGINE},vra");
    for lv in [
        "",
        "avxq,shuf1",
        ENGINE,
        "avxq,shuf1,vra",
        engine_vra.as_str(),
    ] {
        for sw in [false, true] {
            let mut cfg = Config::default()
                .with_levers(lv)
                .unwrap_or_else(|| panic!("unknown lever in {lv}"));
            if sw {
                on(&mut cfg);
            }
            let got = testkit::run_emulated(&c, Mode::Jit, cfg).expect("jit");
            let d = testkit::diff(&want, &got, 0x8d5);
            assert!(d.is_empty(), "levers {lv:?} switch {sw}: {d}");
        }
    }
}

#[test]
fn maddubs_matches_the_interpreter() {
    let load: String = (0..16)
        .map(|k| format!("vmovdqu {:#x}(%rbp),%ymm{k}; ", 0x100 + 32 * k))
        .collect();
    matches_the_interpreter(
        load.trim_end_matches("; "),
        "vpmaddubsw %ymm7,%ymm0,%ymm1; vpmaddubsw %ymm7,%ymm2,%ymm3; \
         vpmaddubsw %xmm7,%xmm4,%xmm5; vpmaddubsw %ymm7,%ymm6,%ymm8; \
         vpmaddubsw %ymm7,%ymm9,%ymm7; vpmaddubsw %ymm7,%ymm10,%ymm11; \
         vpmaddubsw %ymm7,%ymm0,%ymm12; vpxor %ymm2,%ymm7,%ymm7; \
         vpmaddubsw %ymm7,%ymm0,%ymm13; pmaddubsw %xmm7,%xmm14; \
         vpmaddubsw %ymm7,%ymm14,%ymm15; vpmaddubsw %ymm15,%ymm15,%ymm15; \
         vpmaddubsw 0x40(%rbp),%ymm1,%ymm2; vpmaddubsw 0x40(%rbp),%ymm3,%ymm4; \
         vpmaddubsw %ymm4,%ymm3,%ymm0; vpmaddubsw %ymm4,%ymm0,%ymm9; \
         vpaddw %ymm1,%ymm10,%ymm10; vpaddb %ymm3,%ymm7,%ymm7; vpaddb %ymm11,%ymm0,%ymm0; \
         test $1,%cl; jz 2f; vpmaddubsw %ymm7,%ymm0,%ymm1; 2: vpmaddubsw %ymm7,%ymm2,%ymm3",
        |c| c.maddubs_keep = true,
    );
}
