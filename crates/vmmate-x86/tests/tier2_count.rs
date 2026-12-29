//! VMMATE_X86_TIER2_COUNT=1 (the Octane tier-2 diagnosis): each region counts its
//! entries and its exits by kind in an atomic add, and the counts add up. An inner loop of 64
//! iterations inside an outer one of 50: the inner loop's region is entered from the outer loop
//! and leaves at its end, so it has as many entries as exits (no other exit runs), and the
//! guest's result is the same as without counting.
//! Its own test binary: the switch is read once per process.

use vmmate_x86::jit::{Config, TIER2_COUNT_NAMES, fault, tier2_counts, tier2_log, tier2_stats};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

#[test]
fn tier2_counts_entries_and_exits() {
    // SAFETY: set before anything reads the environment (this binary's only test).
    unsafe { std::env::set_var("VMMATE_X86_TIER2_COUNT", "1") };
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // 2: mov $64,%ecx; 1: add %rcx,%rax; dec %ecx; jnz 1b; dec %edx; jnz 2b
    let code: &[u8] = &[
        0xb9, 64, 0, 0, 0, 0x48, 0x01, 0xc8, 0xff, 0xc9, 0x75, 0xf9, 0xff, 0xca, 0x75, 0xf0,
    ];
    let end = w.code + code.len() as u64;
    // SAFETY: the window is ours while the test holds the testkit lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            tier2: 4,
            ..Config::default()
        },
    );
    emu.add_exit(end);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[reg::RSP] = w.data + 0x8000;
    cpu.gpr[reg::RDX] = 50;
    // SAFETY: code and stack live in the window.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(
        e,
        Exit::Boundary(end),
        "rip {:#x} fault at {:#x} info {:#x}: {:#?}",
        cpu.rip,
        cpu.fault_addr,
        cpu.fault_info,
        tier2_log()
    );
    assert_eq!(cpu.gpr[reg::RAX], 50 * (64 * 65 / 2), "{:#?}", tier2_log());
    assert!(tier2_stats().regions >= 1, "no region: {:#?}", tier2_log());
    let (tot, top) = tier2_counts(8);
    let names: Vec<_> = TIER2_COUNT_NAMES.iter().zip(tot).collect();
    assert!(!top.is_empty(), "no counted region: {:#?}", tier2_log());
    assert!(tot[0] >= 1, "no entry counted: {names:?}");
    let exits: u64 = tot[1..].iter().sum();
    assert!(
        exits >= 1 && exits <= tot[0],
        "exits {exits} for {} entries: {names:?}\n{:#?}",
        tot[0],
        tier2_log()
    );
}
