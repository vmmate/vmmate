//! A page the flag look-ahead cannot track (no smc slot for it, or one given up
//! after `MAX_FAULTS` write faults) has its flags taken as all live, so a rewrite of it that
//! faults nowhere still finds the caller's CF stored. The K5.9 code word goes dirty for such a
//! page: other processes' writers keep their code check.
//! Its own test binary: both tests leave the word dirty for the process (sticky), and the full
//! probe window is process-wide (the tests take turns).

#[path = "flags_ahead/common.rs"]
mod common;

use common::*;
use std::sync::atomic::Ordering;
use vmmate_x86::Exit;
use vmmate_x86::jit::{Config, codeword, fault, smc};

static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn a_target_page_without_a_slot_keeps_the_callers_flags() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    let mut c = Case::new(SRC, Config::default(), None);
    let t = c.target;
    let filled = smc::fill_window_for_tests(c.page().0);
    let (e, _) = c.go(5, 5);
    assert_eq!(e, Exit::Boundary(c.end));
    let old = bytes_at(t, 3);
    let (tracked, unfaulted, dirty) = (
        smc::tracked(t),
        write_unfaulted(t, &old),
        codeword::is_untracked(),
    );
    store(t, &SETB_DL);
    let (e, cpu) = c.go(1, 2);
    smc::empty_slots_for_tests(filled);
    assert_eq!(e, Exit::Boundary(t + 3));
    assert!(
        !tracked && unfaulted && dirty,
        "the page has a slot {tracked}, an unfaulted write landed {unfaulted}, the code word is dirty {dirty}: the case does not test a page without a slot"
    );
    assert_eq!(cpu.gpr[2] & 0xff, 1, "setb: the caller's CF");
}

#[test]
fn a_given_up_target_page_keeps_the_callers_flags() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    let mut c = Case::new(SRC, Config::default(), None);
    let t = c.target;
    let old = bytes_at(t, 3);
    // each round translates the caller, whose look-ahead protects the target's page, and
    // writes the target's own bytes back: a fault, which drops the caller, until the page is
    // given up
    let gave = smc::GIVE_UPS.load(Ordering::Relaxed);
    let mut rounds = 0;
    while smc::GIVE_UPS.load(Ordering::Relaxed) == gave {
        assert!(
            rounds <= smc::MAX_FAULTS + 8,
            "not given up after {rounds} rounds: the writes do not fault"
        );
        let (e, _) = c.go(5, 5);
        assert_eq!(e, Exit::Boundary(c.end));
        store(t, &old);
        rounds += 1;
    }
    // the caller translated once more, its look-ahead met with a given-up page
    let (e, _) = c.go(5, 5);
    assert_eq!(e, Exit::Boundary(c.end));
    assert!(
        codeword::is_untracked(),
        "a given-up page leaves the word clean"
    );
    store(t, &SETB_DL);
    let (e, cpu) = c.go(1, 2);
    assert_eq!(e, Exit::Boundary(t + 3));
    assert_eq!(cpu.gpr[2] & 0xff, 1, "setb: the caller's CF");
}
