//! AES-NI, VEX.128 and VAES with the JIT on a host without FEAT_AES (jit::without_feat_aes):
//! the translator sends every form to the interpreter helper, and the results still match the
//! reference rounds (tests/aes/forms.rs), next to the interpreter's.
//!
//! Its own test binary: the override is process-wide and must come before the first
//! jit::has_aes(), so this binary has one test.

#[path = "aes/forms.rs"]
mod forms;

use vmmate_x86::jit::{self, Config};
use vmmate_x86::{Mode, testkit};

#[test]
fn every_form_without_feat_aes() {
    assert!(
        !jit::without_feat_aes(),
        "the override precedes the first has_aes()"
    );
    let _g = testkit::lock();
    forms::every_form(
        &[
            ("interp", Mode::Interp, Config::default()),
            ("jit-no-feat-aes", Mode::Jit, Config::default()),
        ],
        0xae9,
    );
}
