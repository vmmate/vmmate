//! DEFAULT-ON AUDIT: the shipping translator configuration as a test Config, from
//! allon.txt (one jit::Config::with_levers name per line; names this tree lacks are skipped)
//! plus the engine's default-on fields that have no lever. Shared by difforacle.rs (the allon
//! tiers) and the doa_* tests.
#![allow(dead_code, reason = "each test binary uses a part of it")]

use vmmate_x86::jit::Config;

pub const LEVERS: &str = include_str!("allon.txt");

/// The levers of allon.txt this tree knows, in order.
pub fn known() -> Vec<&'static str> {
    LEVERS
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| Config::default().with_levers(l).is_some())
        .collect()
}

/// The levers of allon.txt this tree does not know yet (a lane's switch not on main).
pub fn unknown() -> Vec<&'static str> {
    LEVERS
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| Config::default().with_levers(l).is_none())
        .collect()
}

/// `base` with every known lever of allon.txt and `extra` (a with_levers list) on, and the
/// engine's default-on fields that no lever sets.
pub fn on(base: Config, extra: &str) -> Config {
    let mut c = base
        .with_levers(&known().join(","))
        .expect("allon.txt: known levers");
    if !extra.is_empty() {
        c = c
            .with_levers(extra)
            .unwrap_or_else(|| panic!("unknown lever in {extra}"));
    }
    c.given_up_checks = true;
    c.vec_plain = true;
    c.inline_ec = true;
    c.ec_ret_slot = true;
    c.native_fpcr = true;
    c
}

/// The shipping configuration on Config::default().
pub fn config() -> Config {
    on(Config::default(), "")
}
