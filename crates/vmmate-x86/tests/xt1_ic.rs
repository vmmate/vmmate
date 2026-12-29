//! x86-emulator.md 10.49: blocks with inline caches through the ahead-of-time
//! worker and the cache's load path. Its own test binary: the cache takes the configuration of
//! the process's first Jit, and these Jits have inline caches on.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use vmmate_x86::jit::ahead;

fn ahead_line() -> String {
    format!("{:?} {:?}", ahead::test_counts(), ahead::test_holds())
}

/// Blocks with inline caches are staged and loaded like any other: the load gives the cache an
/// empty literal and the caller's first call fills it (x86-emulator.md 10.49).
#[test]
fn inline_cache_blocks_load_with_empty_literals() {
    let _s = serial();
    setup("1");
    fresh(true, false);
    const K: u32 = 0x4242;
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
    let base = image(0x5eed_0108, &funs, &[], 0);
    let cfg = vmmate_x86::jit::Config {
        ic_calls: true,
        ic_jumps: true,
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
    assert_eq!(st.ic_fills, 1, "{}", ahead_line());
    assert_eq!(st.ic_off, 0);
}
