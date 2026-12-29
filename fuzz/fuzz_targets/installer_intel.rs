//! Installer intel (vmmate-compatdb): installer kind, tool version and silent argv from an
//! untrusted file (NSIS/Inno/InstallShield/Burn/IExpress/cabinet tables, the MSI compound-file
//! reader) and the redistributables a program needs (imports, COR20 metadata).
//!
//!   cargo +nightly fuzz run -s none installer_intel <work corpus> seeds/installer_intel -- -max_len=1048576
//!
//! Seeds: fuzz/seeds/installer_intel (synthetic, from vmmate-compatdb's test builders:
//! VMMATE_WRITE_FUZZ_SEEDS=<dir> cargo test -p vmmate-compatdb write_fuzz_seeds). Put a scratch
//! corpus first (libFuzzer writes new inputs there). Keep -max_len at 1 MiB or more so mutations
//! reach the InstallShield table and the MSI streams.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_compatdb::installer_intel;

fuzz_target!(|data: &[u8]| {
    let _ = installer_intel(data);
});
