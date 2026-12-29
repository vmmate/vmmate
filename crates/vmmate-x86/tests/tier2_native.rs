//! Tier 2's profile runs the loop in the interpreter, for real (a
//! launch fault under VMMATE_X86_TIER2=1). It must leave guest code where the run loop does: at a
//! registered exit and at native code (the ARM64EC predicate, `Jit::is_exit`). A loop that calls a
//! native function is the case here: the run loop leaves at the call's target, the profile must
//! too, and never decode the native bytes as x86.
//! Its own test binary: the fault handler is process-wide.

use vmmate_x86::jit::{Config, exec, fault, tier2_log, tier2_stats};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

#[test]
fn tier2_profile_stops_at_native_code() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // the native function's page: what lies there is not x86; were it run as x86, these bytes
    // (mov $0x270008,%rsp; ud2) would move RSP off the stack
    let native = w.code + 0x8000;
    let body: &[u8] = &[0x48, 0xc7, 0xc4, 0x08, 0x00, 0x27, 0x00, 0x0f, 0x0b];
    // 1: call native; dec %ecx; jnz 1b
    let rel = (native - (w.code + 5)) as u32;
    let mut code = vec![0xe8];
    code.extend_from_slice(&rel.to_le_bytes());
    code.extend_from_slice(&[0xff, 0xc9, 0x75, 0xf7]);
    let end = w.code + code.len() as u64;
    // SAFETY: the window is ours while the test holds the testkit lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(body.as_ptr(), native as *mut u8, body.len());
    }
    for t2 in [0, 1, 32] {
        let before = tier2_stats();
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                tier2: t2,
                ..Config::default()
            },
        );
        emu.add_exit(end);
        emu.set_native_check(move |a| a >> 12 == native >> 12);
        let mut cpu = CpuState::new();
        cpu.rip = w.code;
        let sp = w.data + 0x8000;
        cpu.gpr[reg::RSP] = sp;
        cpu.gpr[reg::RCX] = 200;
        let mut calls = 0u64;
        loop {
            // SAFETY: code and stack live in the window.
            let e = unsafe { emu.run(&mut cpu) };
            match e {
                // the native function: returns at once (pops its return address)
                Exit::Boundary(a) if a == native => {
                    calls += 1;
                    assert_eq!(cpu.gpr[reg::RSP], sp - 8, "tier2 {t2}: RSP at call {calls}");
                    // SAFETY: the stack slot the call wrote, in the window.
                    cpu.rip = unsafe { *(cpu.gpr[reg::RSP] as *const u64) };
                    cpu.gpr[reg::RSP] += 8;
                }
                Exit::Boundary(a) if a == end => break,
                e => panic!(
                    "tier2 {t2}: {e:?} at rip {:#x} rsp {:#x} after {calls} calls\n{:#?}",
                    cpu.rip,
                    cpu.gpr[reg::RSP],
                    tier2_log()
                ),
            }
        }
        assert_eq!(
            (calls, cpu.gpr[reg::RCX], cpu.gpr[reg::RSP]),
            (200, 0, sp),
            "tier2 {t2}"
        );
        let after = tier2_stats();
        if t2 != 0 {
            let stop = format!("stops at {native:#x}, an exit");
            assert!(
                tier2_log().iter().any(|l| l.contains(&stop)),
                "tier2 {t2}: no profile stopped at the native callee:\n{:#?}",
                tier2_log()
            );
        }
        println!(
            "tier2 {t2}: regions {} refused {} profile steps {}",
            after.regions - before.regions,
            after.refused - before.refused,
            after.profile_steps - before.profile_steps
        );
    }
}

/// Review B L1: a new node on a page not yet verified to run (DEP, guard pages:
/// `exec::verified`) ends the profile, as the run loop asks about the page before it runs
/// anything there. The loop's tail turns onto such a page only once the profile is under way
/// (rcx < 190); the run loop then verifies the page (no Wine here: unknown and readable, so it
/// may run) and the loop finishes.
#[test]
fn tier2_profile_stops_at_an_unverified_page() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let far = w.code + 0x2000;
    // 1: cmp $190,%ecx; jb far; 2: dec %ecx; jnz 1b; end
    // far: jmp 2b
    let mut code = vec![0x81, 0xf9, 190, 0, 0, 0, 0x0f, 0x82];
    code.extend_from_slice(&((far - (w.code + 12)) as u32).to_le_bytes());
    code.extend_from_slice(&[0xff, 0xc9, 0x75, 0xf0]);
    let end = w.code + code.len() as u64;
    let mut back = vec![0xe9];
    back.extend_from_slice(&((w.code + 12).wrapping_sub(far + 5) as u32).to_le_bytes());
    // SAFETY: the window is ours while the test holds the testkit lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(back.as_ptr(), far as *mut u8, back.len());
    }
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            tier2: 32,
            ..Config::default()
        },
    );
    emu.add_exit(end);
    exec::test_set_enabled(true);
    exec::forget(w.code, testkit::CODE_LIMIT as u64);
    exec::allow(w.code);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[reg::RSP] = w.data + 0x8000;
    cpu.gpr[reg::RCX] = 200;
    // SAFETY: code and stack live in the window.
    let e = unsafe { emu.run(&mut cpu) };
    let verified = exec::verified(far);
    exec::test_set_enabled(false);
    assert_eq!(e, Exit::Boundary(end), "{:#?}", tier2_log());
    assert_eq!(cpu.gpr[reg::RCX], 0);
    assert!(verified, "the run loop never verified the far page");
    let stop = format!("stops at {far:#x}, not verified");
    assert!(
        tier2_log().iter().any(|l| l.contains(&stop)),
        "no profile stopped at the unverified page:\n{:#?}",
        tier2_log()
    );
}
