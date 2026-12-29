//! What a store client left on disk in a vmmate environment, read without running anything: the
//! customer-path harness (scripts/customer-path.py, docs/designs/customer-path.md) asks it after each
//! step whether the client updated itself, a sign-in is remembered, a game is installed or has an
//! update pending, and how far Steam Cloud got. The store guard and per-game Mac launchers can use the
//! same readers later. Reads only, never writes; every path is checked against symlinks (fsx); account
//! names, ids and tokens never reach the output.

pub mod bvdf;
pub mod fsx;
pub mod macsteam;
pub mod others;
pub mod steam;
pub mod vdf;

use serde_json::Value;
use std::path::Path;

pub const STORES: &[&str] = &["steam", "battlenet", "epic", "gog", "ea"];

/// One store's state in an environment's drive_c (`since`: the run's start, Unix seconds, so a
/// sign-in made during the run can be told from an older one; 0 = unknown).
pub fn state(store: &str, drive_c: &Path, since: u64) -> Option<Value> {
    Some(match store {
        "steam" => steam::state(drive_c, since),
        "battlenet" => others::battlenet(drive_c),
        "epic" => others::epic(drive_c),
        "gog" => others::gog(drive_c),
        "ea" => others::ea(drive_c),
        _ => return None,
    })
}
