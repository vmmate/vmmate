//! X86-DIFFORACLE (docs/designs/x86-difforacle.md): the correctness oracle for multi-block and
//! whole-function translation. Seeded random programs with a real CFG (difforacle/progen.rs) run
//! under the interpreter (the oracle) and under each tier (difforacle/oracle.rs: tier 1 under
//! several lever sets, tier-1 regions, tier 2); the state at every fault (RIP, GPRs, RFLAGS,
//! YMM, x87, MXCSR, the fault address, the memory) and at the end must be the interpreter's.
//! Then the code is rewritten under a kept translator (host mutations, guest self-modifying code,
//! a guest JIT) and the tiers must run the new code.
//!
//! The fast tests below are the pregate's (a fixed seed range, under 2 minutes under qemu);
//! `fuzz` (ignored) is the long campaign (scripts/x86-difforacle-fuzz.sh): knobs
//! VMMATE_X86_DIFFORACLE_SEED (first seed), _COUNT (programs per bitness), _SECS (time limit),
//! _BITS (64, 32 or both), _TIERS (presets, oracle.rs), _OUT (a file the mismatch reports are
//! appended to), _SMC=1 (guest SMC and guest JIT items), _FAMILY (a DEFAULT-ON AUDIT seed
//! family, progen::Opts::family, or `all` to rotate through them by seed; its default tiers are
//! FAMILY_TIERS). `replay` (ignored) runs one seed and prints its source and every tier's
//! verdict.
//! Its own test binary: the guest-fault handlers and smc are process-wide.

#[path = "difforacle/oracle.rs"]
mod oracle;
#[path = "difforacle/progen.rs"]
mod progen;

use oracle::{Tally, Tier};
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, fault};
use vmmate_x86::testkit::{self, Rng};

/// The tiers the fast tests compare (VMMATE_X86_DIFFORACLE_TIERS overrides).
const FAST_TIERS: &str = "interp,t1,engine,region,dispatch2,t2";
/// Every preset (the long campaign's default).
const ALL_TIERS: &str = "interp,t1,levers,engine,region,dispatch2,t2,t2-levers,givenup,flaginl,addr32fold,pushidx,x87static,x87static-pc64,fscope,fscope-unit,fscope-carrier";

/// DEFAULT-ON AUDIT: the tiers a seed family's campaign compares by default (the
/// shipping translator at tier 1 and over tier 2, and the presets it grew from).
const FAMILY_TIERS: &str = "allon,allon-t2,engine,t2";

/// The generator options of seed `seed` under VMMATE_X86_DIFFORACLE_FAMILY (`all`: the
/// families in turn by seed), or the plain ones.
fn family_opts(bits32: bool, seed: u64) -> progen::Opts {
    match std::env::var("VMMATE_X86_DIFFORACLE_FAMILY").as_deref() {
        Err(_) | Ok("") => progen::Opts::new(bits32),
        Ok("all") => {
            let f = progen::Opts::FAMILIES[(seed % progen::Opts::FAMILIES.len() as u64) as usize];
            progen::Opts::family(bits32, f).expect("family")
        }
        Ok(f) => progen::Opts::family(bits32, f).unwrap_or_else(|| {
            panic!(
                "VMMATE_X86_DIFFORACLE_FAMILY={f}: not one of {:?} or all",
                progen::Opts::FAMILIES
            )
        }),
    }
}

/// Programs per bitness in the fast tests (VMMATE_X86_DIFFORACLE_FAST overrides; the SMC and
/// rewrite tests run a third of it).
fn fast_n() -> u64 {
    env_u64("VMMATE_X86_DIFFORACLE_FAST").unwrap_or(24)
}

fn env_u64(k: &str) -> Option<u64> {
    std::env::var(k).ok().and_then(|v| v.parse().ok())
}

fn bitnesses() -> Vec<bool> {
    // (macOS: i386 programs need the entitled runner's window, testkit::skip_i386)
    let bits = std::env::var("VMMATE_X86_DIFFORACLE_BITS");
    match bits.as_deref() {
        Ok("64") => vec![false],
        Ok("32") if testkit::skip_i386() => {
            panic!(
                "VMMATE_X86_DIFFORACLE_BITS=32: no i386 window (macOS needs the entitled runner)"
            )
        }
        Ok("32") => vec![true],
        _ if testkit::skip_i386() => vec![false],
        _ => vec![false, true],
    }
}

fn campaign(bits32: bool, seeds: std::ops::Range<u64>, smc: bool, tiers: &[&dyn Tier]) -> Tally {
    campaign_with(bits32, seeds, smc, false, tiers)
}

fn campaign_with(
    bits32: bool,
    seeds: std::ops::Range<u64>,
    smc: bool,
    flag_forms: bool,
    tiers: &[&dyn Tier],
) -> Tally {
    let mut o = progen::Opts::new(bits32);
    o.smc = smc;
    o.flag_forms = flag_forms;
    campaign_opts(o, seeds, tiers)
}

fn campaign_opts(o: progen::Opts, seeds: std::ops::Range<u64>, tiers: &[&dyn Tier]) -> Tally {
    let mut tally = Tally::default();
    let lay = oracle::layout(o.bits32);
    for seed in seeds {
        let prog = progen::generate(seed, o, lay);
        oracle::check(&prog, tiers, &mut tally);
    }
    tally
}

fn assert_clean(what: &str, t: &Tally) {
    eprintln!(
        "{what}: {} programs, {} reached the end in the oracle, {} stopped at MAX_EVENTS fault resumptions, {} faults, {} tier runs, sites {:?}, known differences {:?}, not ended {:?}",
        t.programs, t.ended, t.capped, t.faults, t.runs, t.kinds, t.known, t.unended
    );
    assert!(
        t.mismatches.is_empty(),
        "{what}: {} mismatches\n{}",
        t.mismatches.len(),
        t.mismatches.join("\n")
    );
    // the generator's programs run (an instruction the interpreter lacks ends a run early: a
    // generator bug; a fault site in a loop may spend MAX_EVENTS resumptions first)
    assert!(
        (t.ended + t.capped) * 10 >= t.programs * 9,
        "{what}: {} of {} ended, {} stopped at MAX_EVENTS: {:?}",
        t.ended,
        t.programs,
        t.capped,
        t.unended
    );
    assert!(
        !t.kinds.keys().any(|k| k.starts_with("unexpected")),
        "{what}: {:?}",
        t.kinds
    );
    assert!(t.known.keys().all(|k| oracle::KNOWN.contains(k)));
}

fn fast(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers(FAST_TIERS);
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let (t2, r0) = (
        jit::tier2_stats().regions,
        jit::REGIONS.load(Ordering::Relaxed),
    );
    let n = fast_n();
    let base = if bits32 { 1_000_000 } else { 0 };
    let t = campaign(bits32, base..base + n, false, &tiers);
    assert_clean(if bits32 { "i386" } else { "x64" }, &t);
    // every fault kind was reached, and the region tiers formed regions
    assert!(t.kinds.len() >= 9, "fault kinds reached: {:?}", t.kinds);
    let (t2n, rn) = (
        jit::tier2_stats().regions - t2,
        jit::REGIONS.load(Ordering::Relaxed) - r0,
    );
    eprintln!("tier-2 regions {t2n}, tier-1 regions {rn}");
    assert!(rn > 0, "no tier-1 region formed");
    assert!(t2n > 0, "no tier-2 region formed");
}

#[test]
fn x64_programs_match_the_interpreter_in_every_tier() {
    fast(false);
}

#[test]
fn i386_programs_match_the_interpreter_in_every_tier() {
    if testkit::skip_i386() {
        return;
    }
    fast(true);
}

/// XPERF-FLAGINL (Config::flag_inline): programs with TZCNT/LZCNT and SHLD/SHRD items
/// beside every other item, under the engine's levers with and without the switch, and with
/// it alone (no fault_flags); the flags those forms leave undefined are masked. The plain
/// programs of the fast tests run under the switch too (its materializations, conditions
/// and saved CFs of producers from earlier blocks).
#[test]
fn flag_inline_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("interp,engine,flaginl,flaginl-t1");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n();
    for bits32 in bitnesses() {
        let base = if bits32 { 3_000_000 } else { 2_000_000 };
        let t = campaign_with(bits32, base..base + n, false, true, &tiers);
        assert_clean(&format!("flag forms, bits32 {bits32}"), &t);
        let base = if bits32 { 1_000_000 } else { 0 };
        let t = campaign(bits32, base..base + n / 2, false, &tiers);
        assert_clean(
            &format!("plain programs under flaginl, bits32 {bits32}"),
            &t,
        );
    }
}

/// XLAT-2X PUSHIDX (Config::push_index): the plain programs (their PUSH/POP pairs of
/// registers, memory and immediates, PUSHF/POPF, calls and returns) under the engine's levers
/// with the switch and with it alone.
#[test]
fn pushidx_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("interp,engine,pushidx,pushidx-t1");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n();
    for bits32 in bitnesses() {
        let base = if bits32 { 7_000_000 } else { 6_000_000 };
        let t = campaign(bits32, base..base + n, false, &tiers);
        assert_clean(
            &format!("plain programs under pushidx, bits32 {bits32}"),
            &t,
        );
    }
}

/// CALLINL (Config::call_inline): programs whose helpers are often straight-line
/// leaves, under the engine's levers with the switch and with it alone; some call sites were
/// inlined (else the comparison would say nothing about the switch).
#[test]
fn callinl_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("interp,engine,callinl,callinl-t1");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n();
    for bits32 in bitnesses() {
        let s0 = jit::CALLINL_SITES.load(Ordering::Relaxed);
        let mut o = progen::Opts::new(bits32);
        o.leaves = true;
        let base = if bits32 { 5_000_000 } else { 4_000_000 };
        let t = campaign_opts(o, base..base + n, &tiers);
        assert_clean(&format!("leaf programs under callinl, bits32 {bits32}"), &t);
        let sites = jit::CALLINL_SITES.load(Ordering::Relaxed) - s0;
        eprintln!("callinl: bits32 {bits32}: inlined sites {sites}");
        assert!(sites > 0, "bits32 {bits32}: no call site was inlined");
    }
}

/// CALLINL-U and CALLINL-X87 (Config::call_inline_unit, call_inline_x87): the leaf
/// programs translated as function units (UNIT on) whose blocks hold their leaf callees, under
/// the engine's levers and with call continuations alone; some unit call sites were inlined.
#[test]
fn callinl_unit_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("interp,engine,callinl-unit,callinl-unit-t1");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n();
    for bits32 in bitnesses() {
        let s0 = jit::CALLINL_UNIT_SITES.load(Ordering::Relaxed);
        let mut o = progen::Opts::new(bits32);
        o.leaves = true;
        let base = if bits32 { 5_500_000 } else { 4_500_000 };
        let t = campaign_opts(o, base..base + n, &tiers);
        assert_clean(
            &format!("leaf programs under callinl-unit, bits32 {bits32}"),
            &t,
        );
        let sites = jit::CALLINL_UNIT_SITES.load(Ordering::Relaxed) - s0;
        eprintln!("callinl-unit: bits32 {bits32}: unit sites inlined {sites}");
        assert!(sites > 0, "bits32 {bits32}: no unit call site was inlined");
    }
}

/// I386-FSCOPE (Config::fscope): the leaf programs (call/return flag shapes: producers
/// before CALLs, flag readers after RETs, callees that write or read the flags first, faults
/// inside callees) under FLAGS2 with the switch, in blocks and in units, with the carrier; i386
/// and x64 seeds of their own; some call sites were inlined.
#[test]
fn fscope_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // (fscope-carrier runs in the long campaign: NZCV-CARRIER alone mismatches on seed 11000014,
    // x64, with or without FSCOPE; tests/fscope.rs covers FSCOPE under it)
    let spec = std::env::var("VMMATE_X86_DIFFORACLE_TIERS");
    let tiers = oracle::tiers(spec.as_deref().unwrap_or("interp,fscope,fscope-unit"));
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n();
    for bits32 in bitnesses() {
        let s0 = jit::CALLINL_SITES.load(Ordering::Relaxed)
            + jit::CALLINL_UNIT_SITES.load(Ordering::Relaxed);
        let mut o = progen::Opts::new(bits32);
        o.leaves = true;
        let base = if bits32 { 11_100_000 } else { 11_000_000 };
        let t = campaign_opts(o, base..base + n, &tiers);
        assert_clean(&format!("leaf programs under fscope, bits32 {bits32}"), &t);
        let sites = jit::CALLINL_SITES.load(Ordering::Relaxed)
            + jit::CALLINL_UNIT_SITES.load(Ordering::Relaxed)
            - s0;
        eprintln!("fscope: bits32 {bits32}: inlined sites {sites}");
        assert!(sites > 0, "bits32 {bits32}: no call site was inlined");
    }
}

/// XLAT-LINK (Config::t2_poll, t2_ret_fwd, call_lit, ring_fault): the plain programs (loops,
/// calls) under tier 2 with both switches, alone and over the levers. These programs' regions
/// seldom hold a whole loop, so the counters are printed, not asserted: tests/xlink.rs has the
/// loop-shaped kernels that exercise the switches.
#[test]
fn xlink_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("interp,t2,t2link,t2link-levers,t1link");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n();
    for bits32 in bitnesses() {
        let c = |k: &std::sync::atomic::AtomicU64| k.load(Ordering::Relaxed);
        let s0 = (
            c(&jit::T2POLL_LATCH),
            c(&jit::T2POLL_COVERED),
            c(&jit::T2_RET_JOIN),
        );
        let base = if bits32 { 9_000_000 } else { 8_000_000 };
        let t = campaign(bits32, base..base + n, false, &tiers);
        assert_clean(
            &format!("plain programs under t2link and t1link, bits32 {bits32}"),
            &t,
        );
        let s = (
            c(&jit::T2POLL_LATCH) - s0.0,
            c(&jit::T2POLL_COVERED) - s0.1,
            c(&jit::T2_RET_JOIN) - s0.2,
        );
        eprintln!(
            "t2link: bits32 {bits32}: latch {} covered {} ret_join {} regions {}",
            s.0,
            s.1,
            s.2,
            jit::tier2_stats().regions
        );
    }
}

/// SIMDLOWER (Config::simd_lower): the plain programs (their shuffles, RCP/RSQRT and
/// conversions) under the engine's levers with the switch and with it alone, against the
/// interpreter with the switch (RCP/RSQRT's bits are the lowered ones there too).
#[test]
fn simdlower_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("interp-simdlower,simdlower,simdlower-t1");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n();
    for bits32 in bitnesses() {
        let base = if bits32 { 7_000_000 } else { 6_000_000 };
        let t = campaign_opts(progen::Opts::new(bits32), base..base + n, &tiers);
        assert_clean(&format!("programs under simdlower, bits32 {bits32}"), &t);
    }
}

/// XPERF-ADDR32FOLD (Config::addr32_fold): the plain i386 programs under the engine's
/// levers with the switch (it changes nothing in x64 code: Jit::new clears it there).
#[test]
fn addr32_fold_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("interp,engine,addr32fold");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n();
    for bits32 in bitnesses().into_iter().filter(|&b| b) {
        let t = campaign(bits32, 1_000_000..1_000_000 + n, false, &tiers);
        assert_clean("plain i386 programs under addr32fold", &t);
    }
}

/// Guest self-modifying code (stores into a later instruction of its own block, or into a helper
/// it calls in a loop) and a guest JIT (templates copied into a buffer, called, overwritten,
/// called again).
#[test]
fn guest_smc_and_guest_jit_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("t1,engine,t2");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let n = fast_n() / 3;
    for bits32 in bitnesses() {
        let base = 2_000_000 + if bits32 { 1_000_000 } else { 0 };
        let t = campaign(bits32, base..base + n, true, &tiers);
        assert_clean(if bits32 { "i386 smc" } else { "x64 smc" }, &t);
    }
}

/// Host-side mutations of translated code: a program runs in a kept engine, its immediates and
/// forward branch conditions are rewritten in place (with a flush notification half the time; x86
/// needs none), and the same engine must run the new code as the interpreter does; then the old
/// bytes go back and it must run them again.
#[test]
fn rewritten_code_is_seen_by_a_kept_translator() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("t1,engine,region,t2");
    let mut changed = 0;
    let mut runs = 0;
    let mut mismatches = Vec::new();
    let n = fast_n() / 3;
    for bits32 in bitnesses() {
        let lay = oracle::layout(bits32);
        let base = 4_000_000 + if bits32 { 1_000_000 } else { 0 };
        for seed in base..base + n {
            let prog = progen::generate(seed, progen::Opts::new(bits32), lay);
            if prog.patches.is_empty() {
                continue;
            }
            let mut rng = Rng(seed | 1);
            let mutated = oracle::mutate(&prog.code, &prog.patches, &mut rng);
            let mut mprog = progen::generate(seed, progen::Opts::new(bits32), lay);
            mprog.code = mutated.clone();
            let want0 = oracle::run_fresh(&prog, &oracle::oracle());
            let want1 = oracle::run_fresh(&mprog, &oracle::oracle());
            if !matches!(
                oracle::compare(&prog, &want0, &want1, &oracle::oracle()),
                oracle::Verdict::Same
            ) {
                changed += 1;
            }
            for t in &tiers {
                oracle::install(&prog.code, &lay);
                let mut eng = t.engine(bits32);
                let got0 = oracle::run(&prog, eng.as_mut());
                // rewrite the bytes that differ, in place, under the kept translations
                for (k, (&a, &b)) in prog.code.iter().zip(&mutated).enumerate() {
                    if a != b {
                        // SAFETY: the code window is ours under testkit::lock; a page smc
                        // protected takes the write through its fault handler.
                        unsafe { std::ptr::write_volatile((lay.code + k as u64) as *mut u8, b) };
                    }
                }
                if seed % 2 == 0 {
                    eng.invalidate(lay.code, prog.code.len() as u64);
                }
                let got1 = oracle::run(&mprog, eng.as_mut());
                oracle::install(&prog.code, &lay);
                let got2 = oracle::run(&prog, eng.as_mut());
                runs += 3;
                for (p, want, got, phase) in [
                    (&prog, &want0, &got0, "before"),
                    (&mprog, &want1, &got1, "rewritten"),
                    (&prog, &want0, &got2, "restored"),
                ] {
                    if let oracle::Verdict::Mismatch(d) =
                        oracle::compare(p, want, got, t as &dyn Tier)
                    {
                        // (the tier's own name, so the replay line parses; the phase in the text)
                        let d =
                            format!("  phase: {phase} (a rewrite under a kept translator)\n{d}");
                        mismatches.push(oracle::report(p, t.name(), &d));
                    }
                }
            }
        }
    }
    eprintln!("mutations: {runs} runs, {changed} programs whose rewrite changed the result");
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(
        changed > 0,
        "no rewrite changed a result: the check has no teeth"
    );
}

/// A seed names its program: the same source and bytes every time, other seeds differ.
/// DEFAULT-ON AUDIT: the plain programs under the shipping translator (allon.txt:
/// every default-on and about-to-be-on switch, NZCV-CARRIER, FLAGS2, the RMW levers, REPBULK
/// and the MMX levers included) at tier 1 and over tier 2. The "engine" preset is the PR-era
/// lever set and lacks most of them.
#[test]
fn allon_programs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    eprintln!(
        "allon levers this tree lacks (skipped): {:?}",
        oracle::allon::unknown()
    );
    let tiers32 = oracle::tiers("allon,allon-t2");
    let tiers64 = oracle::tiers("allon,allon-t2,allon-x64,allon-x64-t2");
    let n = fast_n();
    for bits32 in bitnesses() {
        let tiers: Vec<&dyn Tier> = if bits32 { &tiers32 } else { &tiers64 }
            .iter()
            .map(|t| t as &dyn Tier)
            .collect();
        let base = if bits32 { 31_000_000 } else { 30_000_000 };
        let t = campaign(bits32, base..base + n, false, &tiers);
        assert_clean(&format!("programs under allon, bits32 {bits32}"), &t);
        let t = campaign(bits32, base + 500_000..base + 500_000 + n / 3, true, &tiers);
        assert_clean(&format!("smc programs under allon, bits32 {bits32}"), &t);
    }
}

/// DEFAULT-ON AUDIT: each seed family (progen::Opts::family: faults right after
/// producers and carried edges, crossing and narrow read-modify-writes, line-crossing operands,
/// long and overlapping strings and strings into the guard page, MMX runs) under the shipping
/// translator at tier 1 and over tier 2, and their new fault sites reached.
#[test]
fn default_on_families_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers32 = oracle::tiers("allon,allon-t2");
    let tiers64 = oracle::tiers("allon,allon-t2,allon-x64,allon-x64-t2");
    let n = (fast_n() / 2).max(4);
    let mut kinds = std::collections::BTreeSet::new();
    for (k, f) in progen::Opts::FAMILIES.iter().enumerate() {
        for bits32 in bitnesses() {
            let tiers: Vec<&dyn Tier> = if bits32 { &tiers32 } else { &tiers64 }
                .iter()
                .map(|t| t as &dyn Tier)
                .collect();
            let base = 40_000_000 + k as u64 * 100_000 + if bits32 { 50_000 } else { 0 };
            let o = progen::Opts::family(bits32, f).expect("family");
            let t = campaign_opts(o, base..base + n, &tiers);
            assert_clean(&format!("family {f}, bits32 {bits32}"), &t);
            kinds.extend(t.kinds.into_keys());
        }
    }
    for k in ["split-rmw", "narrow-rmw", "rep-movs"] {
        assert!(kinds.contains(k), "no {k} site reached: {kinds:?}");
    }
}

/// Seed 1795990564974 of the rep family diverges from the interpreter (r14, ymm11's
/// upper half, 14 bytes at data+0x50) under fault_flags + nzcv_carrier + rmw_pend + flaginl +
/// flags2 + statemap, the engine's default set when RMW_PEND was on; leaving any one out clears
/// it. Fixed (Tr::x87_tails set a pending record aside; carrier.rs
/// x87_tails_keep_a_pending_rmw_record), which turned RMW_PEND back on.
#[test]
fn ole549_rep_seed_matches_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("m6=fault_flags+nzcv_carrier+rmw_pend+flaginl+flags2+statemap");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let seed = 1_795_990_564_974;
    let o = progen::Opts::family(false, "rep").expect("family");
    assert_ne!(
        seed % 4,
        3,
        "the campaign generates this seed without guest SMC"
    );
    let t = campaign_opts(o, seed..seed + 1, &tiers);
    assert_clean("rep seed 1795990564974", &t);
}

/// SMC seed 31500007 (bits32) under allon left the run loop a record of
/// kind LOGIC and size 0 (flags.rs sign_bit overflowed in debug builds): an RMWPEND `dec` right
/// after another, its values over FOP and FS2, and its JNZ leaving for code that reads no flag
/// (Tr::f2_exit wrote nothing, so FOP held the DEC's result). Fix: FOP gets a
/// valid kind on such an exit.
#[test]
fn rmw_pend_flagless_exit_seed_matches_the_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let tiers = oracle::tiers("allon,allon-t2");
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let seed = 31_500_007;
    let mut o = progen::Opts::new(true);
    o.smc = true;
    let t = campaign_opts(o, seed..seed + 1, &tiers);
    assert_clean("RMWPEND flagless exit seed 31500007", &t);
}

/// Plain block-ending `Op::Jcc` with a pending RMWPEND record whose result
/// sits in FOP (`p2.names(FOP)`), a fall-through that reads a flag (`live_in(next, 2) != 0`), and
/// a taken target that writes all flags before reading them (`live_in(target, 2) == 0`). Pins
/// that this shape matches the interpreter under the shipping config (`xlate_jcc = true`, where
/// `Tr::one` canonicalizes `f2` before `Op::Jcc`) and with `xlate_jcc = false` (where the first
/// translation enters the sub-branch, `statemap::check` rejects it and the second canonicalizes
/// `f2` before `Op::Jcc`).
#[test]
fn rmw_pend_jcc_taken_flagless_exit_matches_the_interpreter() {
    use vmmate_x86::{CpuState, Emulator, Exit, Mode};

    fault::install_guest_faults();
    let _g = testkit::lock();

    for bits32 in bitnesses() {
        let base = if bits32 { "%ebx" } else { "%rbx" };
        let src = format!(
            "{}_p:\n\
             movl $4, ({base})\n\
             addl %ecx, %eax\n\
             decl ({base})\n\
             jnz 1f\n\
             setz %dl\n\
             jmp 2f\n\
             1:\n\
             xorl %edx, %edx\n\
             2:\n\
             _e:\n",
            if bits32 { ".code32\n" } else { "" },
        );
        let code = testkit::assemble(&src)
            .unwrap_or_else(|e| panic!("assemble: {e}\n{src}"))
            .func("p")
            .to_vec();
        let w = if bits32 {
            testkit::window32()
        } else {
            testkit::window()
        };
        let run_one = |mode: Mode, mut cfg: jit::Config| -> (Exit, CpuState, u32) {
            // SAFETY: the window is mapped read/write and guarded by testkit::lock().
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
                std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
                std::ptr::write_bytes(w.data as *mut u8, 0, 0x2000);
            }
            cfg.bits32 = bits32;
            let mut emu = if mode == Mode::Jit {
                // Match vmmate-xtajit/src/lib.rs: cold misses translate as plain blocks
                // (units only on hot entries), so FLAGS2 + RMWPEND run on the block.
                let shared = jit::SharedJit::new(cfg);
                shared.lock().set_unit_hot(true);
                Emulator::with_shared(shared)
            } else {
                Emulator::with_config(mode, cfg)
            };
            let end = w.code + code.len() as u64;
            emu.add_exit(end);
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = w.code;
            cpu.gpr[0] = 100; // RAX
            cpu.gpr[1] = 7; // RCX
            cpu.gpr[2] = 0x55; // RDX
            cpu.gpr[3] = w.data + 0x1000; // RBX
            cpu.gpr[4] = w.data + 0x1800; // RSP
            cpu.set_rflags(0x202);
            cpu.mxcsr = 0x1f80;
            cpu.bits32 = bits32 as u64;
            // SAFETY: code, data and stack are in the mapped test window.
            let exit = unsafe { emu.run(&mut cpu) };
            assert_eq!(exit, Exit::Boundary(end), "bits32 {bits32}: {exit:x?}");
            // SAFETY: w.data + 0x1000 is mapped and aligned.
            let mem = unsafe { *((w.data + 0x1000) as *const u32) };
            (exit, *cpu, mem)
        };

        let (_, want, want_mem) = run_one(Mode::Interp, jit::Config::default());
        assert_eq!(want.gpr[2], 0, "bits32 {bits32}: taken target did not run");
        for xlate_jcc in [true, false] {
            let mut cfg = oracle::allon::config();
            cfg.xlate_jcc = xlate_jcc;
            let (_, got, got_mem) = run_one(Mode::Jit, cfg);
            assert_eq!(
                got_mem, want_mem,
                "bits32 {bits32} xlate_jcc {xlate_jcc}: memory mismatch"
            );
            assert_eq!(
                got.gpr, want.gpr,
                "bits32 {bits32} xlate_jcc {xlate_jcc}: gpr mismatch"
            );
            assert_eq!(
                got.rflags() & 0xcd5,
                want.rflags() & 0xcd5,
                "bits32 {bits32} xlate_jcc {xlate_jcc}: rflags mismatch"
            );
        }
    }
}

/// The families are deterministic too, and each changes the plain program of its seed.
#[test]
fn families_are_deterministic() {
    let lay = oracle::layout(false);
    for f in progen::Opts::FAMILIES {
        let o = progen::Opts::family(false, f).expect("family");
        let (a, b) = (progen::generate(77, o, lay), progen::generate(77, o, lay));
        assert_eq!(a.src, b.src, "family {f}");
        assert_ne!(
            a.src,
            progen::generate(77, progen::Opts::new(false), lay).src,
            "family {f} generates the plain program"
        );
    }
}

#[test]
fn generator_is_deterministic() {
    let _g = testkit::lock();
    let lay = oracle::layout(false);
    let a = progen::generate(7, progen::Opts::new(false), lay);
    let b = progen::generate(7, progen::Opts::new(false), lay);
    let c = progen::generate(8, progen::Opts::new(false), lay);
    assert_eq!(a.src, b.src);
    assert_eq!(a.code, b.code);
    assert_eq!(a.data, b.data);
    assert_ne!(a.src, c.src);
}

/// The long campaign (scripts/x86-difforacle-fuzz.sh): seeds from _SEED, up to _COUNT programs
/// per bitness or _SECS seconds; each seed is logged before it runs (a hang names its seed); every
/// mismatch is reported (to _OUT too) and the run goes on; fails at the end if any.
#[test]
#[ignore]
fn fuzz() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let start = std::time::Instant::now();
    let first = env_u64("VMMATE_X86_DIFFORACLE_SEED").unwrap_or(10_000_000);
    let count = env_u64("VMMATE_X86_DIFFORACLE_COUNT").unwrap_or(u64::MAX / 4);
    let secs = env_u64("VMMATE_X86_DIFFORACLE_SECS").unwrap_or(600);
    let smc = std::env::var("VMMATE_X86_DIFFORACLE_SMC").as_deref() == Ok("1");
    let out = std::env::var("VMMATE_X86_DIFFORACLE_OUT").ok();
    let family = std::env::var_os("VMMATE_X86_DIFFORACLE_FAMILY").is_some();
    let tiers = oracle::tiers(if family { FAMILY_TIERS } else { ALL_TIERS });
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let mut total = Tally::default();
    let mut seed = first;
    let mut done = 0;
    'outer: while done < count {
        for bits32 in bitnesses() {
            if start.elapsed().as_secs() >= secs {
                break 'outer;
            }
            if quiet_window() {
                eprintln!("QUIET an FPS quiet window began: stopped before seed {seed}");
                break 'outer;
            }
            let mut o = family_opts(bits32, seed);
            eprintln!(
                "SEED {seed} {}{}",
                if bits32 { 32 } else { 64 },
                if o.family.is_empty() {
                    String::new()
                } else {
                    format!(" {}", o.family)
                }
            );
            o.smc = smc || seed % 4 == 3;
            let prog = progen::generate(seed, o, oracle::layout(bits32));
            let mut t = Tally::default();
            oracle::check(&prog, &tiers, &mut t);
            for m in &t.mismatches {
                eprintln!("{m}");
                if let Some(f) = &out {
                    use std::io::Write;
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(f)
                    {
                        let _ = writeln!(f, "{m}");
                    }
                }
            }
            total.add(t);
        }
        seed += 1;
        done += 1;
    }
    eprintln!(
        "FUZZ seeds {first}..{seed}: {} programs, {} ended, {} faults, {} tier runs, {} mismatches, known {:?}, sites {:?}, {} s",
        total.programs,
        total.ended,
        total.faults,
        total.runs,
        total.mismatches.len(),
        total.known,
        total.kinds,
        start.elapsed().as_secs()
    );
    assert!(
        total.mismatches.is_empty(),
        "{} mismatches",
        total.mismatches.len()
    );
}

/// The Mac's FPS quiet window marker (CLAUDE.md): a campaign stops at the next seed.
fn quiet_window() -> bool {
    cfg!(target_os = "macos")
        && std::env::var_os("VMMATE_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".vmmate")))
            .is_some_and(|h| h.join("locks/quiet").exists())
}

/// One seed (VMMATE_X86_DIFFORACLE_SEED, _BITS, _TIERS, _SMC, _LEAVES): its source, then each tier's
/// verdict.
#[test]
#[ignore]
fn replay() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let seed = env_u64("VMMATE_X86_DIFFORACLE_SEED").expect("VMMATE_X86_DIFFORACLE_SEED");
    let bits32 = std::env::var("VMMATE_X86_DIFFORACLE_BITS").as_deref() == Ok("32");
    let mut o = family_opts(bits32, seed);
    o.smc = std::env::var("VMMATE_X86_DIFFORACLE_SMC").as_deref() == Ok("1");
    o.leaves = std::env::var("VMMATE_X86_DIFFORACLE_LEAVES").as_deref() == Ok("1");
    let prog = progen::generate(seed, o, oracle::layout(bits32));
    println!("{}", prog.src);
    for s in &prog.sites {
        println!(
            "site {} at +{:#x} resume +{:#x} undef {:#x}",
            s.what, s.at, s.resume, s.undef
        );
    }
    let tiers = oracle::tiers(if o.family.is_empty() {
        FAST_TIERS
    } else {
        FAMILY_TIERS
    });
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let trace = |name: &str, tr: &oracle::Trace| {
        let ev: Vec<String> = tr
            .events
            .iter()
            .map(|e| match e {
                oracle::Ev::End(s) => format!("end+{:#x}", s.rip),
                oracle::Ev::Fault(f, s) => format!("{f:?}+{:#x}", s.rip),
                oracle::Ev::Stray(a, _) => format!("stray {a:#x}"),
            })
            .collect();
        println!("{name}: {}", ev.join(" "));
    };
    trace("oracle", &oracle::run_fresh(&prog, &oracle::oracle()));
    for t in &tiers {
        if bits32 && !t.runs32() || oracle::has_page_faults(&prog) && !t.takes_page_faults() {
            println!("{}: skipped (no i386 or no page faults)", t.name());
            continue;
        }
        trace(t.name(), &oracle::run_fresh(&prog, *t));
    }
    let mut t = Tally::default();
    oracle::check(&prog, &tiers, &mut t);
    println!("{t:?}");
    for m in &t.mismatches {
        println!("{m}");
    }
}
