//! A page that held only bytes the flag look-ahead read (no block of its own) and
//! was given up for it must be tracked once code of its own is translated there. Each write
//! to such a page drops the caller that read it, the caller's next translation protects the
//! page again, and after `smc::MAX_FAULTS` rounds the page is given up: right for the caller
//! (it then keeps every flag), but the slot stayed given up when code was first translated in
//! the page itself, so that code's writes were never seen (a method compiled into the page
//! behind a hot caller, with W^X off).
//!
//! What a Linux host shows: the caller and the page it reads ahead into are 32 KiB apart, so
//! they are different host pages at 4 KiB and at 16 KiB. Its own test binary: smc and the
//! fault handler are process-wide.

#[path = "flags_ahead/common.rs"]
mod common;

use common::*;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{Config, fault, smc};
use vmmate_x86::{CpuState, Exit};

/// The tests share the fault handler and the table: one at a time.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `mov eax, v; nop; nop` (7 bytes).
fn mov_eax(v: u32) -> [u8; 7] {
    let b = v.to_le_bytes();
    [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90]
}

/// The caller of `SRC` translated, and its Jcc target's page given up through the look-ahead
/// alone: each round translates the caller, whose look-ahead protects the page, and writes
/// the target's bytes back (a fault that drops the caller). Nothing in the page ever ran.
fn ahead_only_page_given_up(cfg: Config) -> Case {
    smc::enable();
    fault::install_guest_faults();
    let mut c = Case::new(SRC, cfg, None);
    let old = bytes_at(c.target, 3);
    let gave = smc::GIVE_UPS.load(Ordering::Relaxed);
    let mut rounds = 0;
    while smc::GIVE_UPS.load(Ordering::Relaxed) == gave {
        assert!(
            rounds <= smc::MAX_FAULTS + 8,
            "not given up after {rounds} rounds: the writes do not fault"
        );
        let (e, _) = c.go(5, 5);
        assert_eq!(e, Exit::Boundary(c.end));
        store(c.target, &old);
        rounds += 1;
    }
    assert!(
        smc::audit(c.target).contains(" given-up "),
        "{}",
        smc::audit(c.target)
    );
    c
}

/// A method written into the page (5), run, rewritten with plain stores and no notification
/// (6), run again: what the second run returns.
fn a_method_in_the_page(c: &mut Case) -> u64 {
    let f = c.target + 0x400;
    assert_eq!(f & !(smc::page_size() - 1), c.page().0);
    c.emu.add_exit(f + 7);
    let run = |c: &mut Case| {
        let mut cpu = CpuState::new();
        cpu.rip = f;
        // SAFETY: the code lies in the case's mapping and touches no memory.
        let e = unsafe { c.emu.run(&mut cpu) };
        assert_eq!(e, Exit::Boundary(f + 7));
        cpu.gpr[0] & 0xffff_ffff
    };
    store(f, &mov_eax(5));
    assert_eq!(run(c), 5);
    store(f, &mov_eax(6));
    run(c)
}

#[test]
fn code_in_a_page_given_up_for_look_ahead_reads_is_tracked() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut c = ahead_only_page_given_up(Config::default());
    let undone = smc::GIVE_UPS_UNDONE.load(Ordering::Relaxed);
    let b = a_method_in_the_page(&mut c);
    assert!(
        b == 6
            && !smc::audit(c.target).contains(" given-up ")
            && smc::GIVE_UPS_UNDONE.load(Ordering::Relaxed) == undone + 1,
        "a method translated in a page given up for look-ahead reads alone returns {b} after its rewrite (6: as rewritten; 5: its old translation, the writes took no fault); {}",
        smc::audit(c.target)
    );
    // the caller still reads its target right: rewritten to read CF, then taken
    store(c.target, &SETB_DL);
    let (e, cpu) = c.go(1, 2);
    assert_eq!(e, Exit::Boundary(c.target + 3));
    assert_eq!(cpu.gpr[2] & 0xff, 1, "setb: the caller's CF");
}

/// The other side: a page given up while a method of its own kept coming back from the same
/// bytes (data next to code) stays given up when another method is translated in it. Taking
/// such a page back would bring its fault per data write back.
#[test]
fn a_page_given_up_for_its_own_code_stays_given_up() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    let mut c = Case::new(SRC, Config::default(), None);
    // (the case's mapping is used for its memory only: the caller never runs)
    let (f, g, data) = (c.target + 0x400, c.target + 0x500, c.target + 0x800);
    for a in [f, g] {
        c.emu.add_exit(a + 7);
    }
    let run = |c: &mut Case, at: u64| {
        let mut cpu = CpuState::new();
        cpu.rip = at;
        // SAFETY: the code lies in the case's mapping and touches no memory.
        let e = unsafe { c.emu.run(&mut cpu) };
        assert_eq!(e, Exit::Boundary(at + 7));
        cpu.gpr[0] & 0xffff_ffff
    };
    store(f, &mov_eax(1));
    let gave = smc::GIVE_UPS.load(Ordering::Relaxed);
    for k in 0..smc::MAX_FAULTS + 8 {
        assert_eq!(run(&mut c, f), 1);
        store(data, &k.to_le_bytes());
    }
    assert!(smc::GIVE_UPS.load(Ordering::Relaxed) > gave);
    let undone = smc::GIVE_UPS_UNDONE.load(Ordering::Relaxed);
    store(g, &mov_eax(2));
    assert_eq!((run(&mut c, g), run(&mut c, f)), (2, 1));
    assert!(
        smc::audit(f).contains(" given-up ")
            && smc::GIVE_UPS_UNDONE.load(Ordering::Relaxed) == undone,
        "{}",
        smc::audit(f)
    );
}

/// The claim that `VMMATE_X86_GIVENUP_CHECK=1` covers code on a given-up page, for a page
/// given up this way: the method's block compares its bytes at entry.
#[test]
fn the_entry_check_covers_code_in_such_a_page() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut c = ahead_only_page_given_up(Config {
        given_up_checks: true,
        ..Config::default()
    });
    assert_eq!(a_method_in_the_page(&mut c), 6);
}
