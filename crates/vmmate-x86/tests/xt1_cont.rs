//! Config::call_cont blocks through the persistent cache's load path: a block
//! that goes on after a guest call carries its continuations in its record, so it is staged,
//! loaded and run like any other (a drop of a loaded block patches its continuations as a
//! translated block's: tc::rebuild hands them to Block::conts). Its own test binary: the cache takes the configuration of the process's
//! first Jit, and these Jits have call continuations on.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use vmmate_x86::jit::ahead;

fn ahead_line() -> String {
    format!("{:?} {:?}", ahead::test_counts(), ahead::test_holds())
}

/// `lea rax, [b]; call rax; add eax, 1; ret` with call continuations: the caller's block goes on
/// after the call, and its staged record is used at the guest's miss (no translation of it).
#[test]
fn call_continuation_blocks_load_from_the_cache() {
    let _s = serial();
    setup("1");
    fresh(true, false);
    const K: u32 = 0x4243;
    let (a, b) = (TEXT, TEXT + SLOT);
    let disp = (b as i64 - (a as i64 + 7)) as i32;
    let mut ca = vec![0x48, 0x8d, 0x05];
    ca.extend(disp.to_le_bytes());
    ca.extend([0xff, 0xd0, 0x83, 0xc0, 0x01, 0xc3]);
    let mut cb = vec![0xb8];
    cb.extend(K.to_le_bytes());
    cb.push(0xc3);
    let funs = [
        Fun {
            rva: a,
            code: ca,
            unwind: Unwind::Primary,
        },
        Fun {
            rva: b,
            code: cb,
            unwind: Unwind::Primary,
        },
    ];
    let base = image(0x5eed_0109, &funs, &[], 0);
    let cfg = vmmate_x86::jit::Config {
        call_cont: true,
        ..Default::default()
    };
    let mut emu = vmmate_x86::Emulator::with_config(vmmate_x86::Mode::Jit, cfg);
    emu.add_exit(base + EXIT as u64);
    stage(&mut emu, base);
    let before = compiled(&emu);
    for _ in 0..3 {
        assert_eq!(call(&mut emu, base, a, 0), K as u64 + 1);
    }
    let st = emu.jit_stats().expect("a JIT");
    assert_eq!(st.compiled - before, 0, "{}", ahead_line());
}
