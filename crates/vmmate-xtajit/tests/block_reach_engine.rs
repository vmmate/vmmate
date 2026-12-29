//! An i386 function entry whose block passes a TBZ's reach (32 KiB), with the Config
//! the engine runs i386 code under (`i386_config`, as `process_jit32` builds it from an unset
//! environment), no diagnostic lever. Tier 2's function counter (T2FUNC, on with TIER2_I386 where
//! tier 2 takes heads: hardware TSO) puts a TBNZ at the block's start whose target, the ask stub,
//! follows the block's code: past 32 KiB of code the translator panicked "TBZ out of reach"
//! (r91a, i386 Valley). The block is now translated again with fewer instructions.

use std::sync::atomic::Ordering::SeqCst;

use vmmate_x86::Mode;
use vmmate_x86::jit::{BLOCK_REACH_GIVEUP, Config, Tso, fault, t2f_block_words};
use vmmate_x86::testkit;

/// The engine's i386 Config with hardware TSO forced so tier 2 takes heads even where this test
/// process cannot turn it on (translated only or single-threaded here).
fn i386_hw_config() -> Config {
    let c = vmmate_xtajit::i386_config();
    assert!(
        c.tier2_func && c.tier2 != 0 && c.tier2_i386,
        "the engine's i386 Config counts function entries: {c:?}"
    );
    Config {
        tso: Tso::Hardware,
        ..c
    }
}

/// A leaf of `n` x87 runs (ESI source, EDI destination) in a frame, one block from its entry
/// to the RET (its first instruction one tier 2 takes a head at: not an x87 one).
fn leaf(n: usize) -> String {
    let mut s = String::from("push %ebp; mov %esp,%ebp; ");
    for k in 0..n {
        let o = (k % 64) * 8;
        s += &format!("fldl {o}(%esi); fmull 8(%esi); faddl 16(%esi); fstpl {o}(%edi); ");
    }
    s + "pop %ebp; ret"
}

fn assemble32(body: &str) -> Vec<u8> {
    let src = format!(".code32\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .unwrap_or_else(|e| panic!("assemble: {e}"))
        .func("p")
        .to_vec()
}

#[test]
fn an_i386_function_entry_past_a_tbz_reach_translates() {
    let _g = testkit::lock();
    fault::install_guest_faults();
    let cfg = i386_hw_config();
    let code = assemble32(&leaf(300));
    let w = testkit::window();
    vmmate_x86::jit::test_image(w.code, 0x10000);
    // SAFETY: the test window's code region is mapped read/write for the process.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, code.len() + 16) };
    region[..code.len()].copy_from_slice(&code);
    region[code.len()..].fill(0xcc);
    let plain = Config {
        tier2_func: false,
        ..cfg
    };
    let (words, counted) = t2f_block_words(plain, w.code, true).expect("translates");
    assert!(
        !counted && words.len() > 1 << 13,
        "without T2FUNC the entry is one block past a TBZ's reach: {} words",
        words.len()
    );
    let g0 = BLOCK_REACH_GIVEUP.load(SeqCst);
    let (words, counted) = t2f_block_words(cfg, w.code, true).expect("the entry translates");
    assert!(
        BLOCK_REACH_GIVEUP.load(SeqCst) > g0,
        "the entry passed a TBZ's reach and was translated again shorter"
    );
    assert!(
        counted,
        "the entry holds a function counter ({} words)",
        words.len()
    );
    assert!(
        words.len() <= 1 << 13,
        "its counter reaches the ask stub: {} words",
        words.len()
    );
}

#[test]
fn an_i386_function_entry_past_a_tbz_reach_matches_the_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    fault::install_guest_faults();
    let w = testkit::window32();
    let body = format!(
        "lea 0x1000(%ebx),%esi; lea 0x2000(%ebx),%edi; mov $3,%ecx; 1: call 2f; dec %ecx; jnz 1b; jmp 9f; 2: {}; 9:",
        leaf(300)
    );
    let code = assemble32(&body);
    let mut data = vec![0u8; 0x3000];
    for (k, b) in data[0x1000..0x1200].chunks_mut(8).enumerate() {
        b.copy_from_slice(&(1.0 + k as f64 / 8.0).to_le_bytes());
    }
    let mut s = testkit::Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..testkit::Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = testkit::Case {
        name: "reach32",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0x8d5,
    };
    let want = testkit::run_emulated32(&case, Mode::Interp, Config::default()).expect("interp");
    let got = testkit::run_emulated32(&case, Mode::Jit, i386_hw_config()).expect("jit");
    let diff = testkit::diff(&want, &got, 0x8d5);
    assert!(diff.is_empty(), "{diff}");
}
