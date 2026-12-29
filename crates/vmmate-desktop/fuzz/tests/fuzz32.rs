//! The appbar fuzz body under the wine-hosted mutation driver (tests/fuzz32/driver.rs at the
//! repository root), for the i686 build under wine32. Ignored: runs only when asked, with a
//! corpus (see ../Cargo.toml).

#[path = "../../../../tests/fuzz32/driver.rs"]
mod driver;

#[path = "../../src/appbar.rs"]
#[allow(dead_code)]
mod appbar;

mod body {
    include!("../fuzz_targets/body.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_appbar_msg() {
    driver::run("appbar_msg", 4096, body::run);
}
