//! Retired code caches and threads out of generated code (reclaim_park/common.rs)
//! under a bare Config with call continuations.

use vmmate_x86::jit::Config;

#[path = "reclaim_park/common.rs"]
mod common;

fn base() -> Config {
    Config {
        call_cont: true,
        ..Config::default()
    }
}

fn setup() {}

/// A bare Config: an indirect call takes the table's entries from its first execution.
const BARE: bool = true;
