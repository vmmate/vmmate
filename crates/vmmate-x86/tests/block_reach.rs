//! A block whose host code passes a short branch's reach (TBZ 32 KiB; B.cond, CBZ 1 MiB) is
//! translated again with fewer instructions instead of panicking. PGO training of
//! a game on main 1b01e5159e ended in `a64.rs: TBZ out of reach` (status 134, panic=abort)
//! under VMMATE_X86_HELPER_PROFILE, instruction counting and STATS, which grew a block outside
//! a function unit past a TBZ's reach.

use std::sync::atomic::Ordering::SeqCst;
use vmmate_x86::Mode;
use vmmate_x86::jit::{BLOCK_REACH_GIVEUP, Config, HELPER_PROFILE};
use vmmate_x86::state::reg;
use vmmate_x86::testkit::{self, Case, Snap};

/// FNINIT; FLD1; PUSHF; POPF; n x (FLD1; FADDP); FSTP m64 at RSI/ESI: 1 + n stored, one block
/// of 2n + 5 instructions under the levers below (POPF's TF test and the x87 guards: TBZs
/// into the block's tails).
fn code(n: usize) -> Vec<u8> {
    let mut c = vec![0xdb, 0xe3, 0xd9, 0xe8, 0x9c, 0x9d];
    for _ in 0..n {
        c.extend_from_slice(&[0xd9, 0xe8, 0xde, 0xc1]);
    }
    c.extend_from_slice(&[0xdd, 0x1e]);
    c
}

/// The diagnostic levers of the crash forced on: helper profiling, instruction counting (which
/// keeps blocks at `max_block_insts`), and a block cap high enough that one block holds every
/// instruction of [`code`].
fn levers() -> Config {
    HELPER_PROFILE.store(true, SeqCst);
    Config {
        max_block_insts: 4096,
        count_insns: true,
        ..Config::default()
    }
}

const N: usize = 1500;

fn check(run: impl Fn(&Case, Mode, Config) -> (Snap, Vec<u8>), data_at: u64) {
    let c = code(N);
    let mut snap = Snap::default();
    snap.gpr[reg::RSI] = data_at;
    snap.gpr[reg::RSP] = data_at + 0x200;
    snap.mxcsr = 0x1f80;
    let data = vec![0u8; 0x200];
    let case = Case {
        name: "reach",
        code: &c,
        data: &data,
        snap,
        flag_mask: 0,
    };
    let g0 = BLOCK_REACH_GIVEUP.load(SeqCst);
    let i = run(&case, Mode::Interp, Config::default());
    let j = run(&case, Mode::Jit, levers());
    HELPER_PROFILE.store(false, SeqCst);
    let v = f64::from_le_bytes(j.1[..8].try_into().unwrap());
    assert_eq!(v, 1.0 + N as f64, "the JIT's sum");
    let d = testkit::diff(&i, &j, 0);
    assert!(d.is_empty(), "interpreter vs JIT:\n{d}");
    assert!(
        BLOCK_REACH_GIVEUP.load(SeqCst) > g0,
        "the block passed a branch's reach and was translated again shorter"
    );
}

#[test]
fn an_x64_block_past_a_branch_s_reach_is_translated_shorter() {
    let _g = testkit::lock();
    let w = testkit::window();
    check(
        |c, m, cfg| testkit::run_emulated(c, m, cfg).expect("no fault"),
        w.data,
    );
}

#[test]
fn an_i386_block_past_a_branch_s_reach_is_translated_shorter() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    check(
        |c, m, cfg| testkit::run_emulated32(c, m, cfg).expect("no fault"),
        w.data,
    );
}
