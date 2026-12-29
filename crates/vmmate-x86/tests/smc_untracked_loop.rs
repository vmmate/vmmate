//! A loop in a host page that is writable with no smc slot (its probe window full: the table-full
//! shape of `smc_slot_shapes`). Writes there fault nowhere, so the blocks
//! translated from it check their bytes at entry. The loop must run: dropping such a block right
//! after publish kicked its own thread out at every entry, for ever. Its translations must be
//! kept (one per block, not one per entry), and a rewrite must be seen at the next entry. With
//! `VMMATE_X86_SMC_STRICT=0` (the kill switch) the blocks are kept unchecked and the rewrite is
//! not seen, as before SIG2. With tier 2 on, the loop's region is refused: a
//! region does not check its bytes.
//!
//! Its own test binary: smc and the fault handler are process-wide.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc, tier2_stats};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Exit};

/// The loop's offset in its page, and the exit after it.
const LOOP: u64 = 0x100;
const END: u64 = 0x10e;

/// `mov eax, 0; L: inc eax; cmp eax, n; jne L; nop` at `at`.
fn write_loop(at: u64, n: u32) {
    let mut b = vec![0xb8, 0, 0, 0, 0, 0xff, 0xc0, 0x3d];
    b.extend(n.to_le_bytes());
    b.extend([0x75, 0xf7, 0x90]);
    for (i, &x) in b.iter().enumerate() {
        // SAFETY: the test's own read-write mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, x) };
    }
}

/// Runs the loop on a thread of its own: eax at the exit, or None when it did not come back
/// within 20 s (the thread is left behind).
fn run(j: &Arc<SharedJit>, base: u64) -> Option<u32> {
    let (tx, rx) = std::sync::mpsc::channel();
    let j = j.clone();
    std::thread::spawn(move || {
        let mut th = JitThread::new(j);
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = base + LOOP;
        // SAFETY: the loop touches no memory; its page stays mapped (never unmapped here).
        let e = unsafe { th.run(&mut cpu) };
        let _ = tx.send((e, cpu.gpr[reg::RAX] as u32));
    });
    let (e, eax) = rx.recv_timeout(Duration::from_secs(20)).ok()?;
    assert_eq!(e, Exit::Boundary(base + END));
    Some(eax)
}

/// eax of two runs and of a run after the bound was rewritten (no fault), the entry-checked
/// translations after the first and the second run, and the tier-2 regions installed.
/// `tier2`: Config::tier2.
fn case(strict: bool, tier2: u32) -> Result<([u32; 3], [u64; 2], u64), String> {
    smc::set_strict_for_tests(strict);
    let ps = smc::page_size();
    // SAFETY: a fresh anonymous mapping of our own (left mapped: a timed-out run may be in it).
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ps as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    let base = m as u64;
    let filled = smc::fill_window_for_tests(base);
    write_loop(base + LOOP, 10_000);
    let j = SharedJit::new(Config {
        tier2,
        ..Config::default()
    });
    j.lock().add_exit(base + END);
    let before = smc::ENTRY_CHECKED.load(Ordering::Relaxed);
    let regions = tier2_stats().regions;
    let mut eax = [0; 3];
    let mut checked = [0; 2];
    for k in 0..3 {
        if k == 2 {
            write_loop(base + LOOP, 20_000);
        }
        eax[k] = run(&j, base).ok_or_else(|| {
            format!(
                "strict {strict} tier2 {tier2}: run {k} did not come back (kicked out at every entry)"
            )
        })?;
        if k < 2 {
            checked[k] = smc::ENTRY_CHECKED.load(Ordering::Relaxed) - before;
        }
    }
    smc::empty_slots_for_tests(filled);
    Ok((eax, checked, tier2_stats().regions - regions))
}

#[test]
fn a_loop_in_a_page_without_a_slot_runs_and_sees_its_rewrite() {
    smc::enable();
    fault::install_guest_faults();
    let runs = [(true, 0), (false, 0), (true, 32), (false, 32)].map(|(s, t)| (s, t, case(s, t)));
    smc::set_strict_for_tests(true);
    for (strict, tier2, r) in runs {
        eprintln!("strict {strict} tier2 {tier2}: {r:?}");
        let (eax, checked, regions) = r.unwrap();
        if strict {
            assert_eq!(
                eax,
                [10_000, 10_000, 20_000],
                "tier2 {tier2}: the rewrite is seen"
            );
            assert!(
                checked[0] > 0 && checked[1] == checked[0],
                "tier2 {tier2}: translated once with the entry check, then kept ({checked:?})"
            );
            assert_eq!(regions, 0, "a region over the page is refused");
        } else {
            assert_eq!(
                eax, [10_000; 3],
                "VMMATE_X86_SMC_STRICT=0 tier2 {tier2}: kept unchecked, the rewrite unseen"
            );
            assert_eq!(checked, [0, 0], "VMMATE_X86_SMC_STRICT=0: no entry check");
        }
    }
}
