//! TIER3 WP-G: the tier-3 switches (STATEMAP, FLAGS2, YWB, UNIT; docs/designs/x86-tier3.md) as
//! tiers of the X86-DIFFORACLE oracle (docs/designs/x86-difforacle.md). Seeded programs with a
//! real CFG and fault sites run under the interpreter and under each tier-3 arm; the state at
//! every fault (RIP, GPRs, RFLAGS, YMM, x87, MXCSR, the fault address, memory) and at the end
//! must be the interpreter's. Plans/tier3-function-translation.md 3.1: precise state at every
//! guest fault with the switches on, proven with a fault at every access.
//!
//! The arms sit on the engine's tier-1 levers (every, ic, fault_flags, x87_t1), with the four
//! tier-3 fields set off first whatever Config::default() says, so an arm turns on only what it
//! names: t3-off (VMMATE_X86_FUNC=0), t3-statemap, t3-flags2, t3-ywb, t3-unit, t3-func
//! (VMMATE_X86_FUNC=1). t3-func-plain is func without fault_flags (flags at a fault are then
//! not compared: EmuTier::precise_fault_flags).
//!
//! Fast tests (pregate and Mac crate runs): VMMATE_X86_TIER3_ORACLE_N programs per width
//! (default 24) at the generator's fault density and as many with a fault site in every third
//! item, plus guest SMC and guest JIT programs. x64 everywhere; i386 where the window below
//! 4 GiB can be mapped, on macOS in the signed runner. The long run is
//! scripts/x86-difforacle-fuzz.sh with
//! --tiers "t1,tier3=every+ic+fault_flags+x87_t1+statemap+flags2+ywb+unit".
//! Its own test binary: the guest-fault handlers and smc are process-wide.

#[allow(
    dead_code,
    reason = "the shared oracle files; this binary uses part of them"
)]
#[path = "difforacle/oracle.rs"]
mod oracle;
#[allow(
    dead_code,
    reason = "the shared oracle files; this binary uses part of them"
)]
#[path = "difforacle/progen.rs"]
mod progen;

use oracle::{EmuTier, Tally, Tier};
use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit;

/// The engine's tier-1 levers (xtajit config_from_env's defaults as Config levers).
const ENGINE: &str = "every,ic,fault_flags,x87_t1";

/// VMMATE_X86_FUNC=1 as levers.
const FUNC: &str = "statemap,flags2,ywb,unit";

/// (tier name, tier-3 levers over ENGINE).
const ARMS: &[(&str, &str)] = &[
    ("t3-off", ""),
    ("t3-statemap", "statemap"),
    ("t3-flags2", "statemap,flags2"),
    ("t3-ywb", "statemap,ywb"),
    ("t3-unit", "unit"),
    ("t3-func", FUNC),
];

/// A JIT tier: base levers plus the tier-3 levers, the tier-3 fields off before either.
fn tier(name: &str, base: &str, levers: &str) -> EmuTier {
    let off = Config {
        statemap: false,
        flags2: false,
        ywb: false,
        unit_cap: 0,
        ..Config::default()
    };
    let all = [base, levers]
        .into_iter()
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    let cfg = off
        .with_levers(&all)
        .unwrap_or_else(|| panic!("{name}: unknown lever in [{all}]"));
    EmuTier {
        name: name.into(),
        mode: Mode::Jit,
        cfg,
    }
}

fn arms() -> Vec<EmuTier> {
    let mut v: Vec<EmuTier> = ARMS.iter().map(|&(n, l)| tier(n, ENGINE, l)).collect();
    v.push(tier("t3-func-plain", "", FUNC));
    v
}

fn fast_n() -> u64 {
    std::env::var("VMMATE_X86_TIER3_ORACLE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24)
}

fn campaign(bits32: bool, seeds: std::ops::Range<u64>, fault_rate: u32, smc: bool) -> Tally {
    let tiers = arms();
    let tiers: Vec<&dyn Tier> = tiers.iter().map(|t| t as &dyn Tier).collect();
    let mut tally = Tally::default();
    let lay = oracle::layout(bits32);
    let mut o = progen::Opts::new(bits32);
    o.fault_rate = fault_rate;
    o.smc = smc;
    for seed in seeds {
        let prog = progen::generate(seed, o, lay);
        oracle::check(&prog, &tiers, &mut tally);
    }
    tally
}

/// No mismatch, no unexpected fault, only known differences, at least one fault; with
/// `ends`, 90 % of the programs reach their end in the oracle (a dense-fault program may spend
/// its budget in fault resumptions first).
fn assert_clean(what: &str, t: &Tally, ends: bool) {
    eprintln!(
        "{what}: {} programs, {} ended in the oracle ({} stopped at MAX_EVENTS, not ended {:?}), {} faults, {} tier runs {:?}, sites {:?}, known {:?}",
        t.programs, t.ended, t.capped, t.unended, t.faults, t.runs, t.tier_runs, t.kinds, t.known
    );
    assert!(
        t.mismatches.is_empty(),
        "{what}: {} mismatches\n{}",
        t.mismatches.len(),
        t.mismatches.join("\n")
    );
    assert!(
        !ends || t.ended * 10 >= t.programs * 9,
        "{what}: {} of {} ended",
        t.ended,
        t.programs
    );
    assert!(t.faults > 0, "{what}: no fault reached");
    assert!(
        !t.kinds.keys().any(|k| k.starts_with("unexpected")),
        "{what}: {:?}",
        t.kinds
    );
    assert!(t.known.keys().all(|k| oracle::KNOWN.contains(k)));
    // every arm ran every program the oracle ran: an arm that skipped them cannot pass by
    // absence
    for a in arms() {
        assert_eq!(
            t.tier_runs.get(a.name()).copied().unwrap_or(0),
            t.programs,
            "{what}: arm {} ran {:?} of {} programs",
            a.name(),
            t.tier_runs.get(a.name()),
            t.programs
        );
    }
}

fn fast(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let n = fast_n();
    let base = 5_000_000 + if bits32 { 1_000_000 } else { 0 };
    let w = if bits32 { "i386" } else { "x64" };
    let t = campaign(
        bits32,
        base..base + n,
        progen::Opts::new(bits32).fault_rate,
        false,
    );
    assert_clean(w, &t, true);
    let t = campaign(bits32, base + 500_000..base + 500_000 + n, 3, false);
    assert_clean(&format!("{w} dense faults"), &t, false);
}

#[test]
fn x64_programs_match_the_interpreter_under_every_tier3_arm() {
    fast(false);
}

#[test]
fn i386_programs_match_the_interpreter_under_every_tier3_arm() {
    if testkit::skip_i386() {
        return;
    }
    fast(true);
}

/// Guest self-modifying code and a guest JIT under every arm: a unit or a block with state
/// records must not run stale code or keep stale records.
#[test]
fn guest_smc_matches_the_interpreter_under_every_tier3_arm() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let n = (fast_n() / 3).max(1);
    for &bits32 in testkit::guest_widths() {
        let base = 7_000_000 + if bits32 { 1_000_000 } else { 0 };
        let t = campaign(bits32, base..base + n, 16, true);
        assert_clean(if bits32 { "i386 smc" } else { "x64 smc" }, &t, true);
    }
}

/// The preset spec the long fuzz uses names the same configuration as the t3-func arm.
#[test]
fn the_fuzz_preset_is_the_func_arm() {
    let p = oracle::preset("tier3=every+ic+fault_flags+x87_t1+statemap+flags2+ywb+unit")
        .expect("preset");
    let a = tier("t3-func", ENGINE, FUNC);
    assert!(p.cfg.statemap && p.cfg.flags2 && p.cfg.ywb);
    assert_eq!(p.cfg.unit_cap, a.cfg.unit_cap);
    assert_eq!(format!("{:?}", p.cfg), format!("{:?}", a.cfg));
}
