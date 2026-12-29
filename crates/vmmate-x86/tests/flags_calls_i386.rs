//! In i386 code (WoW64 guests): the look-ahead's target page gets its smc slot
//! before it is read, so a plain store to it drops the caller that skipped its CF store, as in
//! flags_calls_smc.rs. Needs a low 4 GiB mapping (`testkit::map_fixed`: Linux, or macOS with
//! the entitled runner, as i386_jit.rs). Its own test binary: smc and the fault handler are
//! process-wide.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "flags_ahead/common.rs"]
mod common;

use common::*;
use vmmate_x86::Exit;
use vmmate_x86::jit::{Config, fault, smc};

/// The code's place in the low 4 GiB, where WoW64 guests live.
const LOW: u64 = 0x3400_0000;

#[test]
fn an_i386_target_rewritten_by_a_plain_store_does_not_keep_the_callers_skipped_store() {
    if vmmate_x86::testkit::skip_i386() {
        return;
    }
    smc::enable();
    fault::install_guest_faults();
    let cfg = Config {
        bits32: true,
        ..Config::default()
    };
    let mut c = Case::new(SRC, cfg, Some(LOW));
    let (e, _) = c.go(5, 5);
    assert_eq!(e, Exit::Boundary(c.end));
    let (page, page_end) = c.page();
    assert!(
        smc::host_change_matters(page, page_end, false),
        "the target's page has no slot after the look-ahead read it"
    );
    store(c.target, &SETB_DL);
    let (e, cpu) = c.go(1, 2);
    assert_eq!(e, Exit::Boundary(c.target + 3));
    assert_eq!(cpu.gpr[2] & 0xff, 1, "setb: the cmp's CF");
}
