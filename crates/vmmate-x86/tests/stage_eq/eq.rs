//! Shared by the STAGE-MISS equivalence binaries (T1).

use super::common::*;
use vmmate_x86::jit::{Config, stage};
use vmmate_x86::{Emulator, Mode};

/// The blocks of `emu`'s cache: guest entry -> host bytes.
fn blocks(emu: &Emulator) -> std::collections::BTreeMap<u64, Vec<u8>> {
    emu.jit_block_hosts()
        .into_iter()
        .map(|(rip, host, len)| {
            // SAFETY: a block of the emulator's code cache (mapped readable while it lives).
            let b = unsafe { std::slice::from_raw_parts(host as *const u8, len) }.to_vec();
            (rip, b)
        })
        .collect()
}

/// T1: every block a staged miss published is the code a compile
/// under the lock makes with the staging translator's Config, word for word, with tier 2,
/// call inlining and poll-loop detection on (`stage_mode`; `cfg`: the live Config; the
/// reference compiles with `reference`). No links, so no patched branch differs.
pub fn staged_code_is_compiled_code(stage_mode: u8, cfg: Config, reference: Config) {
    let mut funs = corpus(64, 8);
    // flags live across a load that may fault (FLAGS2 keeps them pending there, with a state
    // record): add eax, ecx; mov edx, [rsp+8]; adc eax, edx; ret
    let flags = TEXT + 0x2000;
    funs.push(Fun {
        rva: flags,
        code: vec![0x01, 0xc8, 0x8b, 0x54, 0x24, 0x08, 0x11, 0xd0, 0xc3],
        unwind: Unwind::Primary,
    });
    let run_all = |emu: &mut Emulator, base: u64| {
        for h in (0..64).step_by(8) {
            assert_eq!(call(emu, base, head_rva(h), 1), expect(h, 8));
            assert_eq!(call(emu, base, head_rva(h), 0), expect(h, 8) - 7);
        }
        assert_eq!(call(emu, base, flags, 5), 5);
    };
    let base = image(0x5eed_0510 + stage_mode as u32, &funs, &[], 0);
    stage::test_reset();
    let mut a = Emulator::with_config(Mode::Jit, cfg);
    a.add_exit(base + EXIT as u64);
    a.set_stage_miss(stage_mode, true);
    run_all(&mut a, base);
    let c = stage::test_counts();
    assert!(c[stage::PUBLISHED] >= 32, "{}", stage::summary());
    let mut b = Emulator::with_config(Mode::Jit, reference);
    b.add_exit(base + EXIT as u64);
    run_all(&mut b, base);
    let (ba, bb) = (blocks(&a), blocks(&b));
    let mut same = 0;
    for (rip, code) in &ba {
        let Some(want) = bb.get(rip) else {
            continue;
        };
        if code != want {
            let at = code.iter().zip(want).position(|(x, y)| x != y);
            panic!(
                "block {:#x}: staged {} bytes, compiled {}, first difference at {at:?}",
                rip,
                code.len(),
                want.len()
            );
        }
        same += 1;
    }
    assert!(same >= 32, "only {same} blocks compared");
    assert!(
        ba.contains_key(&(base + flags as u64)) && bb.contains_key(&(base + flags as u64)),
        "the flags block was not compared"
    );
}

pub fn t1_config() -> Config {
    Config {
        tier2: 32,
        call_inline: true,
        spinwait: true,
        link: false,
        fault_flags: true,
        ..Config::default()
    }
}
