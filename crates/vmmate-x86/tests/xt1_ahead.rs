//! Ahead-of-time translation of x64 image functions on a background worker
//! (x86-emulator.md 10.49, `VMMATE_X86_AHEAD=1`): the worker stages an image's .pdata functions,
//! exports and entry point at its first miss; the staged blocks run with the results a
//! translation gives, are refused when their bytes or bindings changed, are dropped with their
//! range, and leave the guest thread nothing to translate when the worker is done first. Its
//! own test binary: the cache and the worker are process-wide; the tests run one at a time.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use std::time::Instant;
use vmmate_x86::jit::{ahead, exec};

const G: usize = 8;

#[test]
fn staged_functions_run_with_their_results() {
    let _s = serial();
    setup("1");
    fresh(true, false);
    let funs = corpus(256, G);
    let base = image(0x5eed_0101, &funs, &[], 0);
    let mut emu = emulator(base);
    stage(&mut emu, base);
    let (staged, ..) = ahead::test_counts();
    // four blocks per calling function (entry, continuation, the add, the epilogue), one per
    // chain end
    assert!(
        staged >= (256 / G * (4 * (G - 1) + 1)) as u64,
        "staged {staged}: {}",
        ahead::test_summary()
    );
    let before = compiled(&emu);
    for h in (0..256).step_by(G) {
        assert_eq!(
            call(&mut emu, base, head_rva(h), 1),
            expect(h, G),
            "chain {h}"
        );
    }
    let (_, used, eager, ..) = ahead::test_counts();
    assert_eq!(eager, 0);
    assert_eq!(
        compiled(&emu) - before,
        0,
        "every block was staged: {}",
        ahead_line()
    );
    assert!(used >= staged * 9 / 10, "used {used} of {staged}");
    // ecx = 0 takes the other branch: staged too
    let before = compiled(&emu);
    assert_eq!(
        call(&mut emu, base, head_rva(8), 0),
        expect(8, G) - (G as u64 - 1)
    );
    assert_eq!(compiled(&emu) - before, 0);
}

fn ahead_line() -> String {
    format!("{:?} {:?}", ahead::test_counts(), ahead::test_holds())
}

#[test]
fn eager_batches_publish_blocks_before_they_run() {
    let _s = serial();
    setup("1");
    fresh(true, true);
    let funs = corpus(256, G);
    let base = image(0x5eed_0102, &funs, &[], 0);
    let mut emu = emulator(base);
    stage(&mut emu, base);
    let (staged, used, eager, ..) = ahead::test_counts();
    let (batches, longest) = ahead::test_holds();
    eprintln!(
        "xt1 eager: staged {staged} published {eager} in {batches} batches, longest hold {longest} ns"
    );
    assert!(eager > 0 && eager == used, "{}", ahead_line());
    assert!(eager <= 32 * batches);
    // (the hold is printed, not asserted: a batch starts no block past its deadline by
    // construction, and one publish under qemu, beside the gate's other runs, takes up to tens
    // of ms; the Mac prices it on a release build)
    let before = compiled(&emu);
    for h in (0..256).step_by(G) {
        assert_eq!(call(&mut emu, base, head_rva(h), 1), expect(h, G));
    }
    assert_eq!(compiled(&emu) - before, 0, "{}", ahead_line());
}

#[test]
fn rewritten_code_runs_its_new_bytes() {
    let _s = serial();
    setup("1");
    fresh(true, false);
    let funs = corpus(256, G);
    let base = image(0x5eed_0103, &funs, &[], 0);
    let mut emu = emulator(base);
    stage(&mut emu, base);
    // chain 160's end returns K(167): written behind the cache's back (no notification), its
    // staged record no longer matches memory and is refused, and so is its caller's (166),
    // whose flag liveness at `call 167` read 167's bytes (x64 flags cross calls)
    let end = base + head_rva(167) as u64;
    assert!(ahead::test_staged(end));
    write_code(end + 1, &0x7777u32.to_le_bytes());
    let want = expect(160, G) - k(167) as u64 + 0x7777;
    assert_eq!(call(&mut emu, base, head_rva(160), 1), want);
    let (_, _, _, refused, ..) = ahead::test_counts();
    assert_eq!(refused, 2, "{}", ahead_line());
    // chain 200's end rewritten with the notification a protection change gives: its staged
    // records are forgotten
    let end = base + head_rva(207) as u64;
    write_code(end + 1, &0x6666u32.to_le_bytes());
    emu.invalidate(end, 6);
    assert!(!ahead::test_staged(end));
    let (.., forgotten, _) = ahead::test_counts();
    assert!(forgotten >= 1);
    let want = expect(200, G) - k(207) as u64 + 0x6666;
    assert_eq!(call(&mut emu, base, head_rva(200), 1), want);
}

#[test]
fn starts_come_from_primary_unwind_data_exports_and_the_entry_in_read_only_code() {
    let _s = serial();
    setup("1");
    fresh(true, false);
    let ret7: Vec<u8> = vec![0xb8, 7, 0, 0, 0, 0xc3];
    let stub: Vec<u8> = vec![
        0x4c, 0x8b, 0xd1, 0xb8, 0x12, 0, 0, 0, 0xf6, 0x04, 0x25, 0x08, 0x03, 0xfe, 0x7f, 0x01,
        0x75, 0x03, 0x0f, 0x05, 0xc3, 0xcd, 0x2e, 0xc3,
    ];
    let f = |rva: u32, code: &Vec<u8>, unwind| Fun {
        rva,
        code: code.clone(),
        unwind,
    };
    let funs = vec![
        f(0x1000, &ret7, Unwind::Primary),
        f(0x1100, &ret7, Unwind::Chained),
        f(0x1200, &ret7, Unwind::None),    // exported only
        f(0x1300, &ret7, Unwind::None),    // the entry point
        f(0x1400, &stub, Unwind::Primary), // a system-call stub
        f(0x1500, &ret7, Unwind::None),    // nothing names it
        f(WTEXT, &ret7, Unwind::Primary),  // in a writable section
    ];
    let base = image(0x5eed_0104, &funs, &[0x1200, WTEXT], 0x1300);
    let mut emu = emulator(base);
    unsafe extern "C" fn resolver(_rip: u64) -> u64 {
        0
    }
    emu.set_x64_resolver(resolver);
    stage(&mut emu, base);
    let at = |r: u32| ahead::test_staged(base + r as u64);
    assert!(at(0x1000), "primary .pdata entry");
    assert!(!at(0x1100), "chained .pdata entry");
    assert!(at(0x1200), "export");
    assert!(at(0x1300), "entry point");
    assert!(!at(0x1400), "system-call stub (the resolver is ntdll's)");
    assert!(!at(0x1500), "not a start");
    assert!(!at(WTEXT), "writable section");
    for r in [0x1000, 0x1200, 0x1300, 0x1500] {
        assert_eq!(call(&mut emu, base, r, 0), 7);
    }
    // an unmap or protection change drops the range's records
    let left = ahead::test_counts().5;
    emu.invalidate(base, SIZE);
    assert_eq!(ahead::test_counts().5, 0, "{left} left before");
}

#[test]
fn a_binding_change_refuses_staged_blocks() {
    let _s = serial();
    setup("1");
    fresh(true, false);
    let funs = corpus(64, G);
    let base = image(0x5eed_0105, &funs, &[], 0);
    let mut emu = emulator(base);
    stage(&mut emu, base);
    // a new exit inside the image (below its code: no staged record lies in the dropped
    // range) changes the image's digest
    emu.add_exit(base + 0x800);
    let before = compiled(&emu);
    assert_eq!(call(&mut emu, base, head_rva(8), 1), expect(8, G));
    let (_, used, _, refused, ..) = ahead::test_counts();
    assert_eq!(used, 0, "{}", ahead_line());
    assert!(refused > 0);
    assert!(compiled(&emu) - before > 0);
}

#[test]
fn with_execute_checks_staged_blocks_verify_their_pages() {
    let _s = serial();
    setup("1");
    fresh(true, true);
    let funs = corpus(256, G);
    let base = image(0x5eed_0106, &funs, &[], 0);
    exec::test_set_enabled(true);
    let mut emu = emulator(base);
    // (the trigger's page only, after add_exit, which forgets its page: no other page of the
    // image is verified)
    exec::allow(base + TRIGGER as u64);
    stage(&mut emu, base);
    let (staged, used, eager, ..) = ahead::test_counts();
    // the staging translator translated pages no guest ran; none was published
    assert!(staged > 0, "{}", ahead_line());
    assert_eq!((used, eager), (0, 0), "{}", ahead_line());
    assert!(!exec::verified(base + TEXT as u64 + 0x1000));
    // (each miss asks about the pages its staged block reads, as at the guest's own miss: no
    // Wine here, so an unknown readable page, which may run)
    let before = compiled(&emu);
    for h in (0..256).step_by(G) {
        assert_eq!(call(&mut emu, base, head_rva(h), 1), expect(h, G));
    }
    assert!(exec::verified(base + TEXT as u64 + 0x1000));
    exec::test_set_enabled(false);
    assert_eq!(compiled(&emu) - before, 0, "{}", ahead_line());
}

/// First launch of a pwsh-shaped start-up: 2,048 cold functions in call chains, each run once,
/// with an empty cache. Translations on the guest thread and wall time with the switch off, on
/// with the worker racing the guest, and on with the worker done first (the bound). qemu's
/// times are printed, not asserted: they are not the Mac's.
#[test]
fn first_launch_pwsh_corpus() {
    let _s = serial();
    setup("1");
    const N: usize = 2048;
    let funs = corpus(N, G);
    let base = image(0x5eed_0107, &funs, &[], 0);
    let run_all = |emu: &mut vmmate_x86::Emulator, from: usize| {
        let t0 = Instant::now();
        for h in (from..N).step_by(G) {
            assert_eq!(call(emu, base, head_rva(h), 1), expect(h, G));
        }
        t0.elapsed()
    };
    // off
    fresh(false, false);
    let mut emu = emulator(base);
    let t_off = run_all(&mut emu, 0);
    let c_off = compiled(&emu);
    drop(emu);
    // on, racing
    fresh(true, false);
    let mut emu = emulator(base);
    let t_race = run_all(&mut emu, 0);
    let c_race = compiled(&emu);
    let race = ahead_line();
    assert!(ahead::test_idle(std::time::Duration::from_secs(300)));
    drop(emu);
    // on, the worker first
    fresh(true, false);
    let mut emu = emulator(base);
    let t0 = Instant::now();
    stage(&mut emu, base);
    let t_stage = t0.elapsed();
    let c0 = compiled(&emu);
    let t_warm = run_all(&mut emu, 0);
    let c_warm = compiled(&emu) - c0;
    eprintln!(
        "xt1 pwsh corpus ({N} functions): off {} ms, {c_off} translations on the guest thread; on (racing) {} ms, {c_race}; on (worker first: staging {} ms) {} ms, {c_warm}; racing {race}",
        t_off.as_millis(),
        t_race.as_millis(),
        t_stage.as_millis(),
        t_warm.as_millis()
    );
    // (at least one translation per function: every function runs once)
    assert!(c_off >= N as u64, "off: {c_off} translations");
    assert!(c_race <= c_off);
    assert_eq!(c_warm, 0, "{}", ahead::test_summary());
}

/// XA2 (x86-emulator.md 10.50): a PE32 image has no .pdata, so its starts are the entry point,
/// the exports and the targets in code of its base relocations (a vtable's entries, a jump
/// table's cases, a pushed callback), each running to the next start; a relocated word that a
/// relocation points at is a table, not code, and pointers into data or writable code are not
/// starts. Parsing only: it runs no i386 code (xt1_ahead32.rs does, on Linux).
#[test]
fn pe32_starts_come_from_relocations_the_entry_and_exports() {
    let _s = serial();
    setup("1");
    fresh(true, false);
    let funs: Vec<Fun> = corpus(64, G)
        .into_iter()
        .map(|f| Fun {
            unwind: Unwind::None,
            ..f
        })
        .collect();
    let (vt, table, imm) = (RDATA + 0x1000, 0x30e00, 0x30d00);
    let relocs = [
        // a vtable in .rdata
        (vt, head_rva(0)),
        (vt + 4, head_rva(8)),
        (vt + 8, head_rva(16)),
        // a jump table in .text and its cases
        (table, head_rva(24) + 5),
        (table + 4, head_rva(32)),
        // instruction immediates in .text: the table's address (not a start), a callback
        (imm, table),
        (imm + 0x10, head_rva(48)),
        // into data, into writable code: not starts
        (vt + 12, RDATA + 0x20),
        (vt + 16, WTEXT + 0x10),
    ];
    let base = image_with(
        0x5eed_0201,
        &funs,
        &[head_rva(60)],
        head_rva(56),
        true,
        &relocs,
        None,
    );
    let (fns, descend) = ahead::test_starts(base, base + head_rva(0) as u64).expect("starts");
    assert!(descend);
    let mut got: Vec<(u32, u32)> = fns
        .iter()
        .map(|&(a, e)| ((a - base) as u32, (e - base) as u32))
        .collect();
    // nearest to the first miss first
    assert_eq!(got[0].0, head_rva(0));
    got.sort();
    let starts = [0, 8, 16, 24, 32, 48, 56, 60].map(head_rva);
    let mut want: Vec<(u32, u32)> = Vec::new();
    let mut s: Vec<u32> = starts.to_vec();
    s[3] += 5;
    for (k, &a) in s.iter().enumerate() {
        // each to the next start; the last to 64 KiB on
        let end = s.get(k + 1).copied().unwrap_or(a + 0x10000);
        want.push((a, end));
    }
    assert_eq!(got, want);
}

/// An x64 image with .pdata keeps its .pdata ranges and is not followed outside them (XT1's
/// behaviour, unchanged by XA2).
#[test]
fn pe32_plus_with_pdata_keeps_its_ranges() {
    let _s = serial();
    setup("1");
    fresh(true, false);
    let funs = corpus(64, G);
    let base = image(0x5eed_0202, &funs, &[head_rva(60)], head_rva(56));
    let (fns, descend) = ahead::test_starts(base, base).expect("starts");
    assert!(!descend);
    assert_eq!(fns.len(), 64);
    for f in &funs {
        let a = base + f.rva as u64;
        assert!(fns.contains(&(a, a + f.code.len() as u64)));
    }
}
