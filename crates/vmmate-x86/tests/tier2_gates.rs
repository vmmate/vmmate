//! Tier 2's gates (Octane: 12-26 k heads profiled per node.exe process and 90 % of
//! them given up, most returning out of the frame): with Config::tier2_span a call's slot
//! never asks for its target, nor a jump back by more than the span (a tail call into code
//! placed before); a loop's own back edge still does. With Config::tier2_heat a head is
//! profiled only at that many exits through its back edge. With Config::tier2_budget, a head
//! asking once the profiles have used their share of the time stays in tier 1 unprofiled.
//! Its own test binary: the tier-2 log and counters are process-wide.

use vmmate_x86::jit::{Config, fault, tier2_log, tier2_stats, tier2_test_charge_profile};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// Runs code from start to the exit at end, rcx = 50 loops each adding 1 to rax; returns the
/// tier-2 log lines it added.
fn run(cfg: Config, code: &[(u64, &[u8])], start: u64, end: u64) -> Vec<String> {
    let w = testkit::window();
    // SAFETY: the window is ours while the test holds the testkit lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        for (at, b) in code {
            std::ptr::copy_nonoverlapping(b.as_ptr(), (w.code + at) as *mut u8, b.len());
        }
    }
    let before = tier2_log();
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(w.code + end);
    let mut cpu = CpuState::new();
    cpu.rip = w.code + start;
    cpu.gpr[reg::RSP] = w.data + 0x8000;
    // SAFETY: code and stack live in the window.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(w.code + end), "{:#?}", tier2_log());
    assert_eq!((cpu.gpr[reg::RAX], cpu.gpr[reg::RCX]), (50, 0));
    let after = tier2_log();
    let n = after
        .len()
        .min(after.len() + before.len().saturating_sub(256));
    after[before.len().min(n)..].to_vec()
}

fn names(log: &[String], a: u64) -> bool {
    log.iter().any(|l| l.contains(&format!(" {a:#x}:")))
}

#[test]
fn far_jumps_and_calls_back_ask_for_no_profile() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // f at 0: inc %rax; ret. 0x3000: mov $50,%ecx; 1: call 3f; dec %ecx; jnz 1b; (end)
    // 3 (0x3010): cmp $0,%ecx; jne f, 0x3019 bytes back (a JMP would be threaded into the block)
    let f: &[u8] = &[0x48, 0xff, 0xc0, 0xc3];
    let mut main = vec![
        0xb9, 50, 0, 0, 0, 0xe8, 6, 0, 0, 0, 0xff, 0xc9, 0x75, 0xf7, 0xcc, 0xcc,
    ];
    main.extend_from_slice(&[0x83, 0xf9, 0x00, 0x0f, 0x85]);
    main.extend_from_slice(&(0u32.wrapping_sub(0x3019)).to_le_bytes());
    // g at 0x100: inc %rax; ret. 0x200: mov $50,%ecx; 1: call g; dec %ecx; jnz 1b; (end)
    let mut near = vec![0xb9, 50, 0, 0, 0, 0xe8];
    near.extend_from_slice(&(0x100u32.wrapping_sub(0x20a)).to_le_bytes());
    near.extend_from_slice(&[0xff, 0xc9, 0x75, 0xf7]);
    let cfg = |span| Config {
        tier2: 32,
        tier2_span: span,
        ..Config::default()
    };
    // without the span the jump back asks for f, which returns out of the frame
    let log = run(cfg(0), &[(0, f), (0x3000, &main)], 0x3000, 0x300e);
    assert!(
        names(&log, w.code),
        "no profile of f without the span: {log:#?}"
    );
    let log = run(cfg(4096), &[(0, f), (0x3000, &main)], 0x3000, 0x300e);
    assert!(
        !names(&log, w.code),
        "f profiled from 0x3019 bytes on: {log:#?}"
    );
    assert!(
        names(&log, w.code + 0x3005),
        "the loop not profiled: {log:#?}"
    );
    let log = run(cfg(0), &[(0x100, f), (0x200, &near)], 0x200, 0x20e);
    assert!(
        names(&log, w.code + 0x100),
        "no profile of g without the span: {log:#?}"
    );
    let log = run(cfg(4096), &[(0x100, f), (0x200, &near)], 0x200, 0x20e);
    assert!(
        !names(&log, w.code + 0x100),
        "a call's slot asked for g: {log:#?}"
    );
    assert!(
        names(&log, w.code + 0x205),
        "the loop not profiled: {log:#?}"
    );
}

#[test]
fn a_head_is_profiled_once_hot() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // mov $50,%ecx; 1: inc %rax; dec %ecx; jnz 1b; (end)
    let code: &[u8] = &[0xb9, 50, 0, 0, 0, 0x48, 0xff, 0xc0, 0xff, 0xc9, 0x75, 0xf9];
    let before = tier2_stats();
    let log = run(
        Config {
            tier2: 8,
            tier2_heat: 4,
            ..Config::default()
        },
        &[(0, code)],
        0,
        12,
    );
    let after = tier2_stats();
    assert_eq!(after.heat_waits - before.heat_waits, 3, "{log:#?}");
    assert_eq!(after.regions - before.regions, 1, "{log:#?}");
    assert!(names(&log, w.code + 5), "{log:#?}");
}

#[test]
fn a_head_over_the_budget_stays_in_tier_1() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // mov $50,%ecx; 1: inc %rax; dec %ecx; jnz 1b; (end)
    let code: &[u8] = &[0xb9, 50, 0, 0, 0, 0x48, 0xff, 0xc0, 0xff, 0xc9, 0x75, 0xf9];
    let cfg = Config {
        tier2: 8,
        tier2_budget: 1,
        ..Config::default()
    };
    // within the grace: profiled
    let before = tier2_stats();
    run(cfg, &[(0, code)], 0, 12);
    let after = tier2_stats();
    assert_eq!(after.regions - before.regions, 1);
    assert_eq!(after.budget_refused, before.budget_refused);
    // the profiles over 1 per mille of the time since the first ask (ten minutes' worth)
    tier2_test_charge_profile(600_000_000_000);
    let log = run(cfg, &[(0, code)], 0, 12);
    let last = tier2_stats();
    tier2_test_charge_profile(-600_000_000_000);
    assert_eq!(last.budget_refused - after.budget_refused, 1, "{log:#?}");
    assert_eq!(last.regions, after.regions, "{log:#?}");
}
