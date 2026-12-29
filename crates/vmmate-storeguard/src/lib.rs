//! Store guard (LS3, plan launchers-customer-use §4 row 1; docs/designs/store-guard.md).
//!
//! Store clients (Steam, Battle.net, Epic, EA, Ubisoft Connect, GOG Galaxy) update themselves,
//! and an update is the most frequent way they break under Wine: CrossOver shipped about 15
//! point releases for it since 23.0. The guard keeps the client that worked:
//!
//! - [`store`]: which client a launch starts, its folders, versions, windows, keep list, pin.
//! - [`fingerprint`]: the client's version from its files (Steam's manifest, Battle.net's build
//!   folders, file sizes and times), read without following links.
//! - [`health`]: does it work after the start (its main or sign-in window renders) or not
//!   (no window in time, a crash loop, a black CEF window), with launchers.py's classifier.
//! - [`guard`]: when to snapshot (each new working version, once), what a broken start means
//!   (an update that broke it: roll back, asking or not; else leave it), the record.
//! - [`snapshot`]: the rollback point, an APFS clone of the client's own folders.
//! - [`restore`]: the client-scoped rollback that keeps games, saves and sign-in.
//! - [`pin`]: Steam's own steam.cfg pin.
//! - [`copy`]: the person's words.
//!
//! The controller (crates/vmmate/src/storeguard.rs) does the I/O: the snapshot (APFS clone), the
//! looks at the windows, the dialog. Off unless VMMATE_STORE_GUARD is set.

pub mod copy;
pub mod fingerprint;
pub mod guard;
pub mod health;
pub mod pin;
pub mod restore;
pub mod snapshot;
pub mod store;

pub use guard::{Mode, SWITCH};
