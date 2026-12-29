//! The ahead worker's staged blocks and tier 2: a staging translator answers
//! Jit::t2_head as the live Jit does, so a staged self-loop leaves its back edge as a slot and
//! its first exits ask Jit::t2_wants for the loop, as a translated block's do. Before, the
//! staging Jit (no smc slot of its own) always answered no, closed the loop inside the block,
//! and tier 2 never saw it. Its own test binary: guest faults are installed (tier 2 needs them)
//! and the cache and the worker are process-wide.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use vmmate_x86::jit::{Config, ahead, fault, tier2_stats};
use vmmate_x86::{Emulator, Mode};

#[test]
fn a_staged_loop_still_tiers_up() {
    let _s = serial();
    setup("1");
    fault::install_guest_faults();
    fresh(true, false);
    // xor eax, eax; L: add eax, 1; dec ecx; jnz L; ret
    let f = Fun {
        rva: TEXT,
        code: vec![0x31, 0xc0, 0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9, 0xc3],
        unwind: Unwind::Primary,
    };
    let base = image(0x5eed_0301, &[f], &[], 0);
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            tier2: 32,
            ..Config::default()
        },
    );
    emu.add_exit(base + EXIT as u64);
    stage(&mut emu, base);
    assert!(
        ahead::test_staged(base + TEXT as u64 + 2),
        "the loop block was not staged: {}",
        ahead::test_summary()
    );
    let before = tier2_stats();
    assert_eq!(call(&mut emu, base, TEXT, 200), 200);
    let (_, used, ..) = ahead::test_counts();
    assert!(
        used > 0,
        "no staged block was used: {}",
        ahead::test_summary()
    );
    let after = tier2_stats();
    assert_eq!(
        after.regions + after.refused - before.regions - before.refused,
        1,
        "the staged loop never asked tier 2: {:#?}",
        vmmate_x86::jit::tier2_log()
    );
}
