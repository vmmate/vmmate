//! A caller's elided flag store must not outlive a rewrite of the code its
//! look-ahead read. The caller's Jcc target sits on another host page that was writable and
//! never translated (no smc slot before the look-ahead read it): the first run never takes the
//! branch, the target is then rewritten with a plain store (no invalidate call) to read CF, and
//! the second run takes the branch. The look-ahead gives that page its slot before reading it,
//! so the store faults and drops what read it; before V1 nothing faulted and the caller's
//! skipped CF store outlived the target's bytes.
//! Its own test binary: smc and the fault handler are process-wide.

#[path = "flags_ahead/common.rs"]
mod common;

use common::*;
use vmmate_x86::Exit;
use vmmate_x86::jit::{Config, codeword, fault, smc, tier2_stats};

/// Whether the host page of `addr` is writable now (`smc::audit`'s host protection).
fn host_writes(addr: u64) -> bool {
    let a = smc::audit(addr);
    let prot: i32 = a
        .split(" host ")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no host protection in {a}"));
    prot & libc::PROT_WRITE != 0
}

/// Every filter in front of `Jit::invalidate` sees the target's page once the look-ahead read
/// it: a commit (`commit_may_matter`), a reset, decommit or unmap (`host_change_matters`
/// contents), a protection change that grants write access or a remote write's retry
/// (`host_change_matters` writable), a queued invalidation (`holds_code`, deferred.rs), and
/// another process's write, which skips its code check only while the K5.9 word is clean: from a
/// clean word, the page refuses a write that takes no fault (a Mach write on our own task), so
/// the writer's retry reaches the host hook. A write from a second process is not run here.
#[test]
fn a_target_rewritten_without_a_fault_does_not_keep_the_callers_skipped_store() {
    smc::enable();
    fault::install_guest_faults();
    assert!(
        !codeword::is_untracked(),
        "the code word is dirty already: the cross-process case would show nothing"
    );
    let mut c = Case::new(SRC, Config::default(), None);
    // equal: the branch is not taken, the target never runs (and is never translated)
    let (e, _) = c.go(5, 5);
    assert_eq!(e, Exit::Boundary(c.end));
    let (page, page_end) = c.page();
    let t = c.target;
    let old = bytes_at(t, 3);
    let seen = [
        ("holds_code", smc::holds_code(t, t + 1)),
        ("commit_may_matter", smc::commit_may_matter(t, 1)),
        (
            "host_change_matters contents",
            smc::host_change_matters(page, page_end, true),
        ),
        (
            "host_change_matters writable",
            smc::host_change_matters(page, page_end, false),
        ),
        (
            "code word (still clean, and an unfaulted write is refused)",
            !codeword::is_untracked() && !write_unfaulted(t, &old),
        ),
    ];
    let missed: Vec<&str> = seen.iter().filter(|s| !s.1).map(|s| s.0).collect();
    store(t, &SETB_DL);
    // 1 - 2 sets CF and clears ZF: the branch is taken and setb reads the cmp's CF
    let (e, cpu) = c.go(1, 2);
    assert_eq!(e, Exit::Boundary(t + 3));
    assert!(
        missed.is_empty() && cpu.gpr[2] & 0xff == 1,
        "filters that drop a change of the target's page: {missed:?}; setb {} (1: the cmp's CF; 0: the caller's skipped store outlived its target's bytes)",
        cpu.gpr[2] & 0xff
    );
}

/// The same with the Jcc a side exit of a tier-2 region (a loop of 200 rounds): the region's
/// exit liveness was read from the target's page, so the store drops the region too.
#[test]
fn a_region_is_dropped_through_the_bytes_its_exit_liveness_read() {
    smc::enable();
    fault::install_guest_faults();
    let cfg = Config {
        tier2: 4,
        ..Config::default()
    };
    let mut c = Case::new(LOOP, cfg, None);
    let regions = tier2_stats().regions;
    let (e, _) = c.go(5, 5);
    assert_eq!(e, Exit::Boundary(c.end));
    assert!(
        tier2_stats().regions > regions,
        "no region installed: the case does not test tier 2"
    );
    let dropped = tier2_stats().requeued;
    store(c.target, &SETB_DL);
    let (e, cpu) = c.go(1, 2);
    assert_eq!(e, Exit::Boundary(c.target + 3));
    assert!(
        tier2_stats().requeued > dropped && cpu.gpr[2] & 0xff == 1,
        "regions dropped {}; setb {} (1: the cmp's CF)",
        tier2_stats().requeued - dropped,
        cpu.gpr[2] & 0xff
    );
}

/// A translator that goes away gives back the write access its look-ahead took
/// (`smc::forget_owner`): the target's page, write-protected only because the caller's
/// look-ahead read it, is writable again once its one owner is dropped, at 4 KiB and 16 KiB
/// pages alike, and a plain store then takes no fault. A page left write-protected with no owner
/// would fault into a handler with nothing to resolve.
#[test]
fn a_dropped_translator_gives_the_look_ahead_page_its_write_access_back() {
    smc::enable();
    fault::install_guest_faults();
    let mut c = Case::new(SRC, Config::default(), None);
    let (e, _) = c.go(5, 5);
    assert_eq!(e, Exit::Boundary(c.end));
    let t = c.target;
    assert!(
        !host_writes(t),
        "the look-ahead left the target's page writable, the case tests nothing: {}",
        smc::audit(t)
    );
    drop(c);
    assert!(
        host_writes(t),
        "the target's page is still write-protected with its only translator gone: {}",
        smc::audit(t)
    );
    store(t, &SETB_DL);
    assert_eq!(bytes_at(t, 3), SETB_DL);
}
