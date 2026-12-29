//! NZCV-CARRIER: a self-loop whose start is a tier-2 head leaves its back
//! edge through the plain Jcc arm's slot. With the producer's record elided (the loop's own
//! liveness: the head writes every flag first, the exit's code too) while the bounded peek at
//! the start still says ARITH (more instructions before the head's flag write than it reads),
//! the slot converts with no record and no held NZCV. Its own test binary: guest faults are
//! installed (tier 2 needs them) and the cache is process-wide.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::{Emulator, Mode};

#[test]
fn a_t2_head_self_loop_with_an_elided_record_takes_the_carrier() {
    let _s = serial();
    setup("1");
    fault::install_guest_faults();
    fresh(false, false);
    // L: 50 x mov eax, ebx; sub ecx, 1; jnz L; xor eax, eax; add eax, 7; ret
    let mut code: Vec<u8> = [0x89, 0xd8].repeat(50);
    code.extend_from_slice(&[0x83, 0xe9, 0x01]);
    let back = -(code.len() as i32 + 2);
    code.extend_from_slice(&[0x75, back as i8 as u8]);
    code.extend_from_slice(&[0x31, 0xc0, 0x83, 0xc0, 0x07, 0xc3]);
    let f = Fun {
        rva: TEXT,
        code,
        unwind: Unwind::Primary,
    };
    let base = image(0x5eed_0710, &[f], &[], 0);
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            tier2: 32,
            nzcv_carrier: true,
            ..Config::default()
        },
    );
    emu.add_exit(base + EXIT as u64);
    assert_eq!(call(&mut emu, base, TEXT, 200), 7);
}
