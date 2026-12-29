//! Store games on the Mac (block LS2, docs/designs/store-macsteam.md), host side only:
//!
//! - [`steam`]: the Windows Steam client's installed games, read from an environment's files.
//! - [`store`]: those games as vmmate app records with Mac launchers, kept in step with the
//!   client's installs and uninstalls.
//! - [`vdf`] and [`shortcuts`]: Mac Steam's binary shortcuts.vdf, read and written byte for byte.
//! - [`macsteam`]: "Add to Mac Steam" as one guarded transaction (Mac Steam closed, backup,
//!   ledger, undo); [`art`]: its grid images re-encoded from the client's cache.
//!
//! Default off behind [`store::SWITCH`] (`VMMATE_STORE_MACSTEAM=1`). Never touches Steam.app or the
//! Windows client; reads no environment variable itself (the controller and the menu-bar app do).

pub mod art;
pub mod kv;
pub mod macsteam;
pub mod running;
pub mod shortcuts;
pub mod steam;
pub mod store;
pub mod vdf;

#[cfg(test)]
mod macsteam_tests;
