//! TIER3 WP-F (jit/funcseed.rs, docs/designs/x86-tier3-funcseed.md): the translator records
//! direct CALL targets for unit seeding only with UNIT on, in x64 and i386 (WoW64) code alike,
//! and such a target outside every image plans a unit over REGION's 4 KiB window; an address
//! that is neither a known function entry nor a CALL target plans none. The recording changes no
//! UNIT=0 code: a block with the calls translates word for word the same before and after a
//! UNIT-on translation recorded its targets (UNIT on forms WP-D's unit there). x64 on
//! every host; i386 runs where the window below 4 GiB can be mapped, on macOS in the signed
//! runner.

use vmmate_x86::jit::{self, Config, Jit, UNIT_CAP_DEFAULT, fault, funcseed, smc};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// Two direct calls of one leaf.
const SRC: &str = "
.globl _entry
_entry:
    call Lf
    call Lf
.globl _end
_end:
    nop
    nop
Lf:
    add $1, %eax
    ret
";

const SPAN: usize = 0x10000;

/// Fresh read/write memory (at `at`, or anywhere): its address.
fn map(at: Option<u64>) -> u64 {
    if let Some(a) = at {
        return testkit::map_fixed(a, SPAN).unwrap_or_else(|| panic!("{a:#x} is taken"));
    }
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            SPAN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// Run SRC (i386 when `bits32`, at `at`) under `unit_cap`: (entry, the leaf's address).
fn run(bits32: bool, at: Option<u64>, unit_cap: u32) -> (u64, u64) {
    smc::enable();
    fault::install_guest_faults();
    let src = if bits32 {
        format!(".code32\n{SRC}")
    } else {
        SRC.to_string()
    };
    let obj = testkit::assemble(&src).expect("assemble");
    let code = &obj.text[obj.sym("entry")..];
    let base = map(at);
    // SAFETY: inside our mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len()) };
    let end = base + (obj.sym("end") - obj.sym("entry")) as u64;
    // (the leaf: the two NOPs after _end, then its ADD)
    let leaf = end + 2;
    let cfg = Config {
        bits32,
        unit_cap,
        ..Config::default()
    };
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(end);
    let mut cpu = CpuState::new();
    cpu.rip = base;
    cpu.bits32 = bits32 as u64;
    cpu.gpr[4] = base + SPAN as u64 - 64;
    cpu.set_rflags(0x202);
    // SAFETY: the code lies in our mapping and touches only its stack there.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(end));
    assert_eq!(cpu.gpr[0] & 0xffff_ffff, 2, "the leaf ran twice");
    (base, leaf)
}

fn check(bits32: bool, at_on: Option<u64>, at_off: Option<u64>) {
    let _g = testkit::lock();
    let (base, leaf) = run(bits32, at_on, UNIT_CAP_DEFAULT);
    assert!(
        funcseed::test_called(leaf),
        "{bits32}: the CALL target is recorded"
    );
    assert_eq!(
        funcseed::test_plan(leaf),
        Some(leaf..leaf + 4096),
        "{bits32}: its window"
    );
    assert_eq!(
        funcseed::test_plan(base),
        None,
        "{bits32}: not a CALL target"
    );
    // switch off: nothing recorded
    let (base_off, leaf) = run(bits32, at_off, 0);
    assert!(
        !funcseed::test_called(leaf),
        "{bits32}: recorded with UNIT off"
    );
    // UNIT=0 code ignores what seeding recorded (the block at the entry holds the first CALL)
    let words = |b: u64, unit_cap| {
        let mut j = Jit::new(Config {
            bits32,
            unit_cap,
            ..Config::default()
        });
        jit::test_translate_words(&mut j, b).expect("translates")
    };
    for b in [base, base_off] {
        funcseed::test_reset();
        let before = words(b, 0);
        words(b, UNIT_CAP_DEFAULT);
        assert!(
            funcseed::test_called(b + (leaf - base_off)),
            "{bits32}: the CALL target"
        );
        assert_eq!(words(b, 0), before, "{bits32}: seeding changed UNIT=0 code");
    }
}

#[test]
fn call_targets_seed_windows_x64() {
    check(false, None, None);
}

#[test]
fn call_targets_seed_windows_i386() {
    if testkit::skip_i386() {
        return;
    }
    check(true, Some(0x3500_0000), Some(0x3502_0000));
}
