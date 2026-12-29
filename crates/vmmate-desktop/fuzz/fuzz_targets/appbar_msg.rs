//! The appbar server's input (WM_COPYDATA payloads and command sequences); body in body.rs.
#![cfg_attr(not(windows), no_main)]

#[path = "../../src/appbar.rs"]
#[allow(dead_code)]
mod appbar;

mod body {
    include!("body.rs");
}

#[cfg(not(windows))]
libfuzzer_sys::fuzz_target!(|data: &[u8]| body::run(data));

/// Windows builds of this package only carry tests/fuzz32.rs (libFuzzer has no windows-gnu runtime).
#[cfg(windows)]
fn main() {}
