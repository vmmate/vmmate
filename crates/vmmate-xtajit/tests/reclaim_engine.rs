//! Retired code caches and threads out of generated code (vmmate-x86's
//! tests/reclaim_park/common.rs) under the engine's own configuration (`x64_config`: every
//! switch the engine reads from its environment, with reclaim forced on here because
//! `VMMATE_X86_CACHE_RECLAIM` is default off (`=1`), plus the NZCV carrier, STATEMAP, FLAGS2,
//! DISPATCH2, split-lock exactness and the rest). Its own test binary: the fault handler, smc
//! and the counters are process-wide.

use vmmate_x86::jit::{Config, smc};

#[path = "../../vmmate-x86/tests/reclaim_park/common.rs"]
mod common;

fn base() -> Config {
    let mut cfg = vmmate_xtajit::x64_config();
    assert!(cfg.inline_ec, "the engine's defaults: {cfg:?}");
    cfg.cache_reclaim = true;
    cfg
}

fn setup() {
    smc::enable();
}

/// The engine's Config: a new indirect call site may first go through the dispatcher.
const BARE: bool = false;
