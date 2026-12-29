//! TIER3 hot-entry units (`Jit::set_unit_hot`, docs/designs/x86-unit.md §7; the i386 translator):
//! without a persistent cache a miss forms no unit, and a back edge's link tiers its target up into
//! one, so cold code costs what it costs with UNIT off. Units really form (translate/unit.rs, no
//! `unitrt::TEST_MARK`). x86-64 guest code: the rule is the translator's, not the guest's.
//! Its own test binary: the counters are process-wide.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt;
use vmmate_x86::jit::{Config, SharedJit, TIER2_TEST_HOOK, Tso, UNIT_CAP_DEFAULT, smc};
use vmmate_x86::{CpuState, Emulator, Exit};

const SIZE: u64 = 0x30000;
const EXIT: u64 = 0x2200f;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A fake PE32+ image at a fresh 64 KiB boundary (as tests/unit_rt_form.rs), read-only.
fn image(code: &[(u64, &[u8])], stamp: u32) -> u64 {
    // SAFETY: a fresh anonymous mapping, trimmed to a 64 KiB aligned image below.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (SIZE + 0x10000) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(m, libc::MAP_FAILED as u64);
    let base = (m + 0xffff) & !0xffff;
    // SAFETY: inside the mapping.
    unsafe {
        let p = base as *mut u8;
        std::ptr::write_bytes(p.add(0x1000), 0xcc, (SIZE - 0x1000) as usize);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = stamp;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        for (rva, bytes) in code {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
    }
    assert_eq!(
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(base as *mut libc::c_void, SIZE as usize, libc::PROT_READ) },
        0
    );
    base
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    vmmate_x86::jit::fault::install();
    vmmate_x86::jit::fault::install_guest_faults();
    g
}

/// A UNIT-on translator, its units only at hot entries when `hot`.
fn fresh(base: u64, hot: bool) -> (Arc<SharedJit>, Emulator) {
    let j = SharedJit::new(Config {
        unit_cap: UNIT_CAP_DEFAULT,
        ..Config::default()
    });
    j.lock().set_unit_hot(hot);
    let mut e = Emulator::with_shared(j.clone());
    e.add_exit(base + EXIT);
    (j, e)
}

fn run(emu: &mut Emulator, at: u64, exit: u64) -> u64 {
    let mut stack = vec![0u64; 512];
    let mut cpu = CpuState::new();
    cpu.rip = at;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    cpu.gpr[0]
}

/// Images discovery indexed or queued so far (the `funcseed:` line's images and pending).
fn discovery() -> (u64, u64) {
    let Some(l) = vmmate_x86::jit::funcseed::stats_line() else {
        return (0, 0);
    };
    let after = |k: &str| -> u64 {
        l.split(k)
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{k} in {l}"))
    };
    (after("images "), after("pending "))
}

fn is_unit(j: &Arc<SharedJit>, rip: u64) -> bool {
    unitrt::block_shape(&j.lock(), rip)
        .unwrap_or_else(|| panic!("{rip:#x} translated"))
        .0
}

/// P 0x1000: mov eax, 0; mov ecx, 50; jmp H (more than 32 pages on: a block of its own). H
/// 0x22000, a loop with a join: add eax, 2; test cl, 1; jz 1f; add eax, 1; 1: dec ecx; jnz H;
/// then the exit at 0x2200f. eax = 100 + 25. H's loop tiers it up into a unit at its back edge;
/// P, which no back edge enters, stays the block its miss made.
#[test]
fn a_back_edge_tiers_its_target_up_into_a_unit() {
    let _g = setup();
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x22000u32 - 0x100f).to_le_bytes());
    let h = [
        0x83, 0xc0, 2, 0xf6, 0xc1, 1, 0x74, 3, 0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf1,
    ];
    let a = image(&[(0x1000, &p), (0x22000, &h)], 0x407e_0001);
    let (t0, u0) = (
        unitrt::HOT_TIERUP.load(Relaxed),
        unitrt::UNITS_PUBLISHED.load(Relaxed),
    );
    let d0 = discovery();
    let (j, mut emu) = fresh(a, true);
    assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 125);
    assert!(unitrt::HOT_TIERUP.load(Relaxed) > t0, "H tiered up");
    assert!(
        vmmate_x86::jit::funcseed::test_idle(std::time::Duration::from_secs(10)),
        "discovery idle"
    );
    assert_eq!(
        discovery(),
        d0,
        "no image indexed or queued for a hot entry"
    );
    assert!(unitrt::UNITS_PUBLISHED.load(Relaxed) > u0, "into a unit");
    let (unit, (lo, end), loops) = unitrt::block_shape(&j.lock(), a + 0x22000).expect("H");
    assert!(unit && loops, "H runs as a unit with its loop");
    assert!(
        lo <= a + 0x22000 && end >= a + EXIT,
        "its span: {lo:#x}..{end:#x}"
    );
    assert!(!is_unit(&j, a + 0x1000), "P is no back edge's target");
    assert_eq!(
        run(&mut emu, a + 0x1000, a + EXIT),
        125,
        "the unit runs again"
    );
}

/// A forward-only diamond at 0x3000: mov eax, 0; xor ecx, ecx; test ecx, ecx; jz 1f; add eax, 1;
/// 1: add eax, 2; jmp exit. eax = 2. Its first miss makes a unit when units form at every miss,
/// and a block under hot-entry units: no back edge ever enters it.
#[test]
fn cold_code_without_a_loop_stays_a_block() {
    let _g = setup();
    let mut d = vec![
        0xb8, 0, 0, 0, 0, 0x31, 0xc9, 0x85, 0xc9, 0x74, 3, 0x83, 0xc0, 1, 0x83, 0xc0, 2, 0xe9,
    ];
    d.extend_from_slice(&((EXIT as u32).wrapping_sub(0x3000 + 22)).to_le_bytes());
    for (hot, stamp) in [(false, 0x407e_0002), (true, 0x407e_0003)] {
        let a = image(&[(0x3000, &d)], stamp);
        let t0 = unitrt::HOT_TIERUP.load(Relaxed);
        let (j, mut emu) = fresh(a, hot);
        assert_eq!(run(&mut emu, a + 0x3000, a + EXIT), 2, "hot {hot}");
        assert_eq!(is_unit(&j, a + 0x3000), !hot, "hot {hot}");
        assert_eq!(
            unitrt::HOT_TIERUP.load(Relaxed),
            t0,
            "nothing tiered up, hot {hot}"
        );
    }
}

/// Without units (UNIT=0) the switch stays off: a back edge tiers nothing up.
#[test]
fn hot_entry_units_need_units_on() {
    let _g = setup();
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x22000u32 - 0x100f).to_le_bytes());
    let h = [
        0x83, 0xc0, 2, 0xf6, 0xc1, 1, 0x74, 3, 0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf1,
    ];
    let a = image(&[(0x1000, &p), (0x22000, &h)], 0x407e_0004);
    let j = SharedJit::new(Config {
        statemap: true,
        ..Config::default()
    });
    j.lock().set_unit_hot(true);
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(a + EXIT);
    let (t0, u0) = (
        unitrt::HOT_TIERUP.load(Relaxed),
        unitrt::UNITS_PUBLISHED.load(Relaxed),
    );
    assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 125);
    assert_eq!(unitrt::HOT_TIERUP.load(Relaxed), t0);
    assert_eq!(unitrt::UNITS_PUBLISHED.load(Relaxed), u0);
    assert!(!is_unit(&j, a + 0x22000));
}

/// Tier 2 on with units (units in tier 2's place cost x64
/// Octane ~40 %): tier 2 takes a hot loop first, so H becomes a region over its canonical block and
/// nothing is translated for a unit, as with UNIT off. Where tier 2 declines the head (here: RCpc
/// TSO, which it does not compile), H's back edge tiers it up into a unit instead, once.
#[test]
fn tier2_takes_hot_loops_before_units() {
    let _g = setup();
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x22000u32 - 0x100f).to_le_bytes());
    let h = [
        0x83, 0xc0, 2, 0xf6, 0xc1, 1, 0x74, 3, 0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf1,
    ];
    let arms = [
        (0, Tso::Hardware, 0x407e_0005),
        (UNIT_CAP_DEFAULT, Tso::Hardware, 0x407e_0006),
        (UNIT_CAP_DEFAULT, Tso::Rcpc, 0x407e_0007),
    ];
    for (unit_cap, tso, stamp) in arms {
        let a = image(&[(0x1000, &p), (0x22000, &h)], stamp);
        let j = SharedJit::new(Config {
            unit_cap,
            tier2: 1,
            tso,
            ..Config::default()
        });
        j.lock().set_unit_hot(true);
        let mut emu = Emulator::with_shared(j.clone());
        emu.add_exit(a + EXIT);
        let (t0, u0, r0) = (
            unitrt::HOT_TIERUP.load(Relaxed),
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            vmmate_x86::jit::tier2_stats().regions,
        );
        let arm = format!("unit_cap {unit_cap} tso {tso:?}");
        assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 125, "{arm}");
        let hot = unitrt::HOT_TIERUP.load(Relaxed) - t0;
        let units = unitrt::UNITS_PUBLISHED.load(Relaxed) - u0;
        let regions = vmmate_x86::jit::tier2_stats().regions - r0;
        if tso == Tso::Rcpc {
            assert_eq!(regions, 0, "tier 2 declines: {arm}");
            assert_eq!((hot, units), (1, 1), "one tier-up, one unit: {arm}");
            assert!(is_unit(&j, a + 0x22000), "H is a unit: {arm}");
        } else {
            assert!(regions > 0, "tier 2 takes H: {arm}");
            assert_eq!((hot, units), (0, 0), "nothing translated for a unit: {arm}");
        }
        assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 125, "again, {arm}");
    }
}

/// While one thread's tier-2 profile or compile of H is in flight, a second thread leaving through
/// H's still unlinked back edge links it in tier 1 instead of tiering H up into a unit, and the
/// region then installs. The first thread waits after compiling
/// (TIER2_TEST_HOOK 3) until the second is done.
#[test]
fn a_second_thread_leaves_a_head_in_flight_to_tier2() {
    let _g = setup();
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x22000u32 - 0x100f).to_le_bytes());
    let h = [
        0x83, 0xc0, 2, 0xf6, 0xc1, 1, 0x74, 3, 0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf1,
    ];
    let a = image(&[(0x1000, &p), (0x22000, &h)], 0x407e_0008);
    let j = SharedJit::new(Config {
        unit_cap: UNIT_CAP_DEFAULT,
        tier2: 1,
        ..Config::default()
    });
    j.lock().set_unit_hot(true);
    let (t0, u0, s0) = (
        unitrt::HOT_TIERUP.load(Relaxed),
        unitrt::UNITS_PUBLISHED.load(Relaxed),
        vmmate_x86::jit::tier2_stats(),
    );
    TIER2_TEST_HOOK.store(3, Relaxed);
    let first = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut emu = Emulator::with_shared(j);
            emu.add_exit(a + EXIT);
            run(&mut emu, a + 0x1000, a + EXIT)
        })
    };
    let t = std::time::Instant::now();
    while vmmate_x86::jit::tier2_stats().profile_steps == s0.profile_steps {
        assert!(t.elapsed().as_secs() < 30, "the first thread profiles H");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(a + EXIT);
    assert_eq!(
        run(&mut emu, a + 0x1000, a + EXIT),
        125,
        "the second thread"
    );
    let (hot, units) = (
        unitrt::HOT_TIERUP.load(Relaxed) - t0,
        unitrt::UNITS_PUBLISHED.load(Relaxed) - u0,
    );
    TIER2_TEST_HOOK.store(0, Relaxed);
    assert_eq!(first.join().expect("the first thread"), 125);
    assert_eq!(
        (hot, units),
        (0, 0),
        "nothing translated for a unit while H was in flight"
    );
    assert_eq!(
        vmmate_x86::jit::tier2_stats().regions - s0.regions,
        1,
        "H's region installed"
    );
}

/// The loop of `a_back_edge_tiers_its_target_up_into_a_unit` with no image around it (its header's
/// MZ cleared): code a JIT wrote into anonymous memory forms no unit, and its back edge links the
/// canonical block (`hot_off_image`; x64 Octane).
#[test]
fn a_back_edge_outside_an_image_forms_no_unit() {
    let _g = setup();
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x22000u32 - 0x100f).to_le_bytes());
    let h = [
        0x83, 0xc0, 2, 0xf6, 0xc1, 1, 0x74, 3, 0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf1,
    ];
    let a = image(&[(0x1000, &p), (0x22000, &h)], 0x407e_00f1);
    // SAFETY: our own mapping, its first page.
    unsafe {
        assert_eq!(
            libc::mprotect(
                a as *mut libc::c_void,
                0x1000,
                libc::PROT_READ | libc::PROT_WRITE
            ),
            0
        );
        *(a as *mut u8) = 0;
        assert_eq!(
            libc::mprotect(a as *mut libc::c_void, 0x1000, libc::PROT_READ),
            0
        );
    }
    let (t0, u0, o0) = (
        unitrt::HOT_TIERUP.load(Relaxed),
        unitrt::UNITS_PUBLISHED.load(Relaxed),
        unitrt::HOT_OFF_IMAGE.load(Relaxed),
    );
    let (j, mut emu) = fresh(a, true);
    assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 125);
    assert_eq!(unitrt::HOT_TIERUP.load(Relaxed), t0, "nothing tiered up");
    assert_eq!(unitrt::UNITS_PUBLISHED.load(Relaxed), u0, "no unit");
    assert!(unitrt::HOT_OFF_IMAGE.load(Relaxed) > o0, "counted");
    assert!(!is_unit(&j, a + 0x22000), "H stays a block");
    assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 125, "and runs again");
}

/// An outer loop whose head tier 2 refuses (`mov dh, dl`: no high-byte writes) around an inner
/// loop it takes: the outer head's back edge tiers it up, and the unit stops at the inner head, so
/// the inner loop stays tier 2's region (units over outer loops took 4 of 7z-q1
/// i386's 35 tier-2 regions). O 0x23000: mov dh, dl; mov edx, 20; I: add eax, 2; dec edx;
/// jnz I; dec ecx; jnz O; jmp exit. eax = 50 * 20 * 2.
#[test]
fn a_unit_stops_at_a_loop_tier2_holds() {
    let _g = setup();
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x23000u32 - 0x100f).to_le_bytes());
    let mut o = vec![
        0x88, 0xd6, 0xba, 20, 0, 0, 0, 0x83, 0xc0, 2, 0xff, 0xca, 0x75, 0xf9, 0xff, 0xc9, 0x75,
        0xee, 0xe9,
    ];
    o.extend_from_slice(&((EXIT as u32).wrapping_sub(0x23000 + 23)).to_le_bytes());
    let a = image(&[(0x1000, &p), (0x23000, &o)], 0x407e_00f2);
    let j = SharedJit::new(Config {
        unit_cap: UNIT_CAP_DEFAULT,
        tier2: 1,
        ..Config::default()
    });
    j.lock().set_unit_hot(true);
    j.lock().set_unit_t2_stop(true);
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(a + EXIT);
    let (t0, r0) = (
        unitrt::HOT_TIERUP.load(Relaxed),
        vmmate_x86::jit::tier2_stats().regions,
    );
    assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 2000);
    assert!(unitrt::HOT_TIERUP.load(Relaxed) > t0, "O tiered up");
    assert!(vmmate_x86::jit::tier2_stats().regions > r0, "tier 2 took I");
    let (unit, (lo, end), _) = unitrt::block_shape(&j.lock(), a + 0x23000).expect("O");
    assert!(
        !unit || end <= a + 0x23007,
        "no unit at O takes in I: {lo:#x}..{end:#x}"
    );
    assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 2000, "again");
}

/// As above, but tier 2 is still counting the inner head's heat when the outer head tiers up:
/// with `tier2_heat` 8 the inner loop's 3 iterations leave it 2 exits in after the first outer
/// pass, and `tier2_span` 8 refuses the outer back edge at once (as the engine's 4 KiB span does
/// for long outer loops). The unit still stops at I, and tier 2 takes it later; a unit over I
/// would keep it in tier 1 for good. eax = 50 * 3 * 2.
#[test]
fn a_unit_stops_at_a_loop_tier2_is_heating() {
    let _g = setup();
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x24000u32 - 0x100f).to_le_bytes());
    let mut o = vec![
        0x88, 0xd6, 0xba, 3, 0, 0, 0, 0x83, 0xc0, 2, 0xff, 0xca, 0x75, 0xf9, 0xff, 0xc9, 0x75,
        0xee, 0xe9,
    ];
    o.extend_from_slice(&((EXIT as u32).wrapping_sub(0x24000 + 23)).to_le_bytes());
    let a = image(&[(0x1000, &p), (0x24000, &o)], 0x407e_00f3);
    let j = SharedJit::new(Config {
        unit_cap: UNIT_CAP_DEFAULT,
        tier2: 1,
        tier2_heat: 8,
        tier2_span: 8,
        ..Config::default()
    });
    j.lock().set_unit_hot(true);
    j.lock().set_unit_t2_stop(true);
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(a + EXIT);
    let (t0, r0) = (
        unitrt::HOT_TIERUP.load(Relaxed),
        vmmate_x86::jit::tier2_stats().regions,
    );
    assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 300);
    assert!(unitrt::HOT_TIERUP.load(Relaxed) > t0, "O tiered up");
    assert!(vmmate_x86::jit::tier2_stats().regions > r0, "tier 2 took I");
    let (unit, (lo, end), _) = unitrt::block_shape(&j.lock(), a + 0x24000).expect("O");
    assert!(
        !unit || end <= a + 0x24007,
        "no unit at O takes in I: {lo:#x}..{end:#x}"
    );
    assert_eq!(run(&mut emu, a + 0x1000, a + EXIT), 300, "again");
}
