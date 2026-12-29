//! "Will it run?" (docs/designs/will-it-run.md): before anything is installed, a verdict for a
//! title, an installer or a program, from vmmate's own test results and a static look at the file.
//!
//! - [`Db`]: the compatibility database `scripts/build-compatdb.py` builds from our results
//!   (compat-v1, games-v1/v2). [`Db::bundled`] is the copy embedded in this binary, so it is covered
//!   by the app's signature and arrives only through signed updates.
//! - [`inspect`]: static, bounded inspection of file bytes (never runs anything); [`msi`]: an
//!   MSI's summary information (its product name), read lazily from the compound file.
//! - [`verdict`]: a query (title, file name, sha256, inspected facts) -> an [`Answer`].
//! - [`check_file`] (unix): read a file the person chose, bounded, and answer for it.
//! - [`profile`], [`facts`], [`resolve()`]: per-title profiles (docs/designs/no-bottles.md): what a
//!   program is (facts from its bytes and folder) and how vmmate runs it (a pure resolver over
//!   layered, typed, declarative profiles).
//! - [`installer_intel`] / [`installer_intel_file`] (unix): the installer kind and its silent command
//!   line, or the redistributables a program needs (docs/designs/installer-intel.md; the controller
//!   uses it only with `VMMATE_INSTALLER_INTEL=1`).
//!
//! All input is untrusted (the DB is ours, but a file is anyone's): no unsafe, no panics, sizes and
//! counts capped.
#![forbid(unsafe_code)]

mod db;
#[cfg(unix)]
pub mod facts;
#[cfg(unix)]
mod file;
mod inspect;
pub mod intel;
pub mod known;
pub mod msi;
mod norm;
mod predict;
pub mod profile;
#[cfg(unix)]
pub mod resolve;
pub mod vcrt;

pub use db::{
    AntiCheatTitle, Card, CrossoverCard, Db, Entry, FORMAT, KindStats, MIN_FORMAT, Override,
    RunCard, Verdict,
};
#[cfg(unix)]
pub use file::{
    APP_HASH_MAX, FileCheck, HASH_MAX, HEAD_MAX, STOPPED, check_file, check_file_capped,
    check_file_until, check_opened, check_reader, check_reader_capped, installer_intel_file,
    installer_intel_opened,
};
pub use inspect::{Facts, inspect};
pub use intel::{Installer, Intel, Need, Step, installer_intel, redist_for_dll};
pub use predict::{ANTI_CHEAT_LABEL, Answer, Candidate, Matched, Query, Source, verdict};
#[cfg(unix)]
pub use resolve::{Field, Resolved, Settings, resolve};

#[cfg(test)]
mod intel_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_card;
#[cfg(test)]
mod tests_msi;
#[cfg(all(test, unix))]
mod tests_profile;
